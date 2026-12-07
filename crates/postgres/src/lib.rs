//! PostgreSQL driver.
//!
//! A lean client on the wire protocol (via `postgres-protocol`), built for one job: streaming large results
//! into the app's columnar storage as fast as the network allows.
//!
//! * Queries use the extended protocol with **text** results, so every value keeps the server's own text
//!   form (numerics, timestamps, arrays never round or reformat), while integers, floats and booleans are
//!   parsed straight from the wire into native columns.
//! * The row limit is enforced by the server (`Execute` with a row count), so `SELECT * FROM huge` with a
//!   limit of 1,000 reads 1,000 rows, not the table.
//! * Rows are decoded from the read buffer without per-row allocation.
//! * Metadata runs on a second connection, so the sidebar stays live while a query streams.
//!
//! CockroachDB speaks the same protocol and emulates the catalog; where it differs (no partition flags,
//! hidden `rowid` columns, its own `SHOW CREATE`, error positions in the detail) the driver follows it. It
//! is recognised by the `crdb_version` it reports, whichever kind the connection was made as.

pub mod conn;
pub mod tls;
pub mod types;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend::Message;
use postgres_protocol::message::frontend;
use sag_core::*;
use tokio::sync::Mutex;

use conn::{ConnOpts, PgConn, error_from_fields, lit, notice_text, send_cancel};
use types::{Decode, builtin, decode_bytea, decode_for, kind_for_category, parse_i64};

/// Opens a PostgreSQL connection.
pub async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    Ok(Arc::new(PgDriver::connect(config, target).await?))
}

struct TableCols {
    schema: String,
    name: String,
    columns: HashMap<i16, String>,
}

/// Which server is on the other end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Postgres,
    Cockroach,
}

impl Flavor {
    /// Schemas the server keeps for itself.
    fn system_schema(self, name: &str) -> bool {
        name == "pg_catalog"
            || name == "information_schema"
            || name.starts_with("pg_toast")
            || name.starts_with("pg_temp")
            || (self == Flavor::Cockroach && (name == "crdb_internal" || name == "pg_extension"))
    }
}

pub struct PgDriver {
    opts: Arc<ConnOpts>,
    /// The kind the connection was made as (PostgreSQL or CockroachDB), for what the app shows.
    kind: DbKind,
    flavor: Flavor,
    main: Mutex<PgConn>,
    /// Backend key of the main connection, for cancel requests.
    key: parking_lot::Mutex<Option<(i32, i32)>>,
    tls: bool,
    meta: Mutex<Option<PgConn>>,
    in_tx: AtomicBool,
    info: ServerInfo,
    types: parking_lot::Mutex<HashMap<u32, (String, ValueKind)>>,
    tables: parking_lot::Mutex<HashMap<u32, Arc<TableCols>>>,
}

impl PgDriver {
    pub async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<PgDriver> {
        let opts = Arc::new(ConnOpts {
            host: target.host.clone(),
            port: target.port,
            tls_host: target.tls_host.clone(),
            user: if config.user.is_empty() { config.kind.default_user().into() } else { config.user.clone() },
            password: config.secrets.password.clone(),
            database: if config.database.is_empty() && config.kind == DbKind::CockroachDb {
                "defaultdb".into()
            } else {
                config.database.clone()
            },
            tls: config.tls.clone(),
            key_passphrase: config.secrets.key_passphrase.clone(),
            read_only: config.read_only,
            application_name: "Sagittarion".into(),
        });
        let mut main = PgConn::connect(&opts).await?;
        let rows =
            main.simple("SELECT current_database(), current_user, current_schema(), pg_backend_pid()::text").await?;
        let r = rows.first().cloned().unwrap_or_default();
        let get = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
        let flavor = if main.params.contains_key("crdb_version") { Flavor::Cockroach } else { Flavor::Postgres };
        let version = match flavor {
            Flavor::Cockroach => cockroach_version(main.params.get("crdb_version").map_or("", String::as_str)),
            Flavor::Postgres => {
                let v = main.params.get("server_version").map_or("", String::as_str);
                format!("PostgreSQL {}", v.split_whitespace().next().unwrap_or(""))
            }
        };
        let db = get(0);
        let mut details = vec![
            ("User".to_string(), get(1)),
            ("Schema".to_string(), get(2)),
            ("Encryption".to_string(), if main.tls { "TLS".into() } else { "None".into() }),
        ];
        if let Some(tz) = main.params.get("TimeZone") {
            details.push(("Time zone".into(), tz.clone()));
        }
        details.push(("Backend PID".into(), get(3)));
        if config.read_only {
            details.push(("Mode".into(), "Read only".into()));
        }
        let info = ServerInfo {
            version,
            label: format!("{db} on {}", target.tls_host),
            details,
            read_only: config.read_only,
            database: Some(db),
        };
        let key = main.key;
        let tls = main.tls;
        Ok(PgDriver {
            opts,
            kind: config.kind,
            flavor,
            main: Mutex::new(main),
            key: parking_lot::Mutex::new(key),
            tls,
            meta: Mutex::new(None),
            in_tx: AtomicBool::new(false),
            info,
            types: parking_lot::Mutex::new(HashMap::new()),
            tables: parking_lot::Mutex::new(HashMap::new()),
        })
    }

    /// Runs a metadata query on the second connection, opening (or reopening) it as needed.
    pub async fn meta_query(&self, sql: &str) -> anyhow::Result<Vec<Vec<Option<String>>>> {
        let mut guard = self.meta.lock().await;
        for attempt in 0..2 {
            if let Some(c) = guard.as_mut()
                && !c.healthy().await
            {
                *guard = None;
            }
            if guard.is_none() {
                let mut c = PgConn::connect(&self.opts).await?;
                // Metadata never needs to write; keep it from holding locks long.
                let _ = c.command("SET statement_timeout = '60s'").await;
                *guard = Some(c);
            }
            let conn = guard.as_mut().unwrap();
            match conn.simple(sql).await {
                Ok(rows) => return Ok(rows),
                Err(e) if e.downcast_ref::<DbError>().is_some() => return Err(e),
                Err(e) => {
                    // Connection-level failure: reconnect once.
                    *guard = None;
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        unreachable!()
    }

    /// The statement connection, ready for the next request. A connection that is gone is replaced first, and
    /// the run is told so. When a transaction or session settings went with it (temporary tables, a role, a
    /// search_path), that is an error, once: the next statement could do something else without them (write
    /// outside the transaction, or to a table in another schema), so it is not run.
    async fn lock_main(&self, ctx: Option<&ExecContext>) -> anyhow::Result<tokio::sync::MutexGuard<'_, PgConn>> {
        let mut guard = self.main.lock().await;
        if guard.busy && !guard.broken {
            // A statement was abandoned mid-answer (the app stopped waiting after a cancel): stop it and read
            // past the rest, keeping the session and any transaction. The cancel is awaited so that it cannot
            // land on the next statement instead.
            let key = *self.key.lock();
            if let Some(key) = key {
                let _ = tokio::time::timeout(DRAIN_TIMEOUT, send_cancel(self.opts.clone(), key, self.tls)).await;
            }
            guard.drain(DRAIN_TIMEOUT).await;
        }
        if guard.healthy().await {
            return Ok(guard);
        }
        let in_tx = guard.tx_status != b'I';
        // Only once connected: if connecting fails, the next try still has the old session to report.
        let c = PgConn::connect(&self.opts)
            .await
            .context("The connection to the server was lost, and connecting again failed")?;
        *self.key.lock() = c.key;
        let session = std::mem::replace(&mut *guard, c).session;
        self.in_tx.store(false, Ordering::Release);
        if let Some(message) = lost_message(in_tx, &session, false) {
            bail!(message);
        }
        if let Some(ctx) = ctx {
            ctx.notice(RECONNECTED);
        }
        Ok(guard)
    }

    /// The error for a statement whose connection failed under it, after the request went out.
    fn lost_running(&self, conn: &mut PgConn, e: anyhow::Error) -> anyhow::Error {
        conn.broken = true;
        let in_tx = conn.tx_status != b'I';
        let session = std::mem::take(&mut conn.session);
        // The next request reconnects; a lost transaction or session is reported here, once.
        conn.tx_status = b'I';
        self.in_tx.store(false, Ordering::Release);
        e.context(lost_message(in_tx, &session, true).unwrap_or_else(|| {
            "The connection to the server was lost while the statement ran, so it may or may not have taken \
             effect. The next statement reconnects"
                .to_string()
        }))
    }

    fn cancel_main(&self) {
        if let Some(key) = *self.key.lock() {
            let opts = self.opts.clone();
            let tls = self.tls;
            tokio::spawn(async move {
                let _ = send_cancel(opts, key, tls).await;
            });
        }
    }

    /// Names and kinds for type oids, and source tables for table oids, resolved on the metadata connection.
    /// Bounded in time: when the metadata connection is busy, results show without that detail.
    async fn resolve(&self, type_oids: &[u32], table_oids: &[u32]) {
        let missing_types: Vec<u32> = {
            let t = self.types.lock();
            type_oids.iter().copied().filter(|o| builtin(*o).is_none() && !t.contains_key(o)).collect()
        };
        let missing_tables: Vec<u32> = {
            let t = self.tables.lock();
            table_oids.iter().copied().filter(|o| *o != 0 && !t.contains_key(o)).collect()
        };
        if missing_types.is_empty() && missing_tables.is_empty() {
            return;
        }
        let list = |v: &[u32]| {
            if v.is_empty() { "0".to_string() } else { v.iter().map(u32::to_string).collect::<Vec<_>>().join(",") }
        };
        let sql = format!(
            "SELECT 't', t.oid::text, format_type(t.oid, NULL), t.typcategory::text, NULL, NULL FROM pg_type t WHERE t.oid IN ({}) \
             UNION ALL \
             SELECT 'c', c.oid::text, n.nspname, c.relname, a.attnum::text, a.attname FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             WHERE c.oid IN ({})",
            list(&missing_types),
            list(&missing_tables)
        );
        let Ok(Ok(rows)) = tokio::time::timeout(Duration::from_millis(1500), self.meta_query(&sql)).await else {
            return;
        };
        let mut types = self.types.lock();
        let mut tables: HashMap<u32, TableCols> = HashMap::new();
        for r in rows {
            let g = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            let Ok(oid) = g(1).parse::<u32>() else { continue };
            if g(0) == "t" {
                let name = g(2);
                let kind = if name.ends_with("[]") { ValueKind::Other } else { kind_for_category(&g(3)) };
                types.insert(oid, (name, kind));
            } else {
                let e = tables.entry(oid).or_insert_with(|| TableCols {
                    schema: g(2),
                    name: g(3),
                    columns: HashMap::new(),
                });
                if let Ok(n) = g(4).parse::<i16>() {
                    e.columns.insert(n, g(5));
                }
            }
        }
        drop(types);
        let mut t = self.tables.lock();
        for (oid, cols) in tables {
            t.insert(oid, Arc::new(cols));
        }
    }

    fn type_info(&self, oid: u32) -> (String, ValueKind) {
        if let Some((n, k)) = builtin(oid) {
            return (n.to_string(), k);
        }
        self.types.lock().get(&oid).cloned().unwrap_or_else(|| (format!("oid {oid}"), ValueKind::Text))
    }

    async fn columns_for(
        &self,
        desc: &postgres_protocol::message::backend::RowDescriptionBody,
    ) -> anyhow::Result<(Vec<ColumnMeta>, Vec<Decode>)> {
        let mut raw = Vec::new();
        let mut fields = desc.fields();
        while let Some(f) = fields.next()? {
            raw.push((f.name().to_string(), f.table_oid(), f.column_id(), f.type_oid()));
        }
        let type_oids: Vec<u32> = raw.iter().map(|r| r.3).collect();
        let table_oids: Vec<u32> = raw.iter().map(|r| r.1).collect();
        self.resolve(&type_oids, &table_oids).await;
        let tables = self.tables.lock();
        let mut cols = Vec::with_capacity(raw.len());
        let mut decs = Vec::with_capacity(raw.len());
        for (name, table_oid, column_id, type_oid) in raw {
            let (tname, kind) = self.type_info(type_oid);
            let mut meta = ColumnMeta::new(name, tname, kind);
            if table_oid != 0
                && let Some(t) = tables.get(&table_oid)
                && let Some(col) = t.columns.get(&column_id)
            {
                meta.source =
                    Some(ColumnSource { table: TableRef::new(Some(&t.schema), t.name.clone()), column: col.clone() });
            }
            decs.push(decode_for(type_oid, kind));
            cols.push(meta);
        }
        Ok((cols, decs))
    }

    /// Runs one statement on the main connection and streams its results. With `retry`, a statement that
    /// failed because the connection was already gone is sent again on a new one: always when the request
    /// could not be sent, and for a statement that only reads when the connection failed before any answer.
    async fn run_statement(&self, sql: &str, ctx: &ExecContext, simple: bool, retry: bool) -> anyhow::Result<()> {
        let mut conn = self.lock_main(Some(ctx)).await?;
        let idle = conn.tx_status == b'I';
        let limit = ctx.max_rows.filter(|n| *n > 0);
        if simple {
            frontend::query(sql, &mut conn.wbuf)?;
        } else {
            frontend::parse("", sql, std::iter::empty(), &mut conn.wbuf)?;
            frontend::bind(
                "",
                "",
                std::iter::empty(),
                std::iter::empty::<()>(),
                |_, _| Ok(postgres_protocol::IsNull::Yes),
                std::iter::empty(),
                &mut conn.wbuf,
            )
            .map_err(|_| anyhow::anyhow!("Could not encode the statement"))?;
            frontend::describe(b'P', "", &mut conn.wbuf)?;
            // One more row than the limit tells us whether the result was cut.
            let max = limit.map(|l| (l + 1).min(i32::MAX as u64) as i32).unwrap_or(0);
            frontend::execute("", max, &mut conn.wbuf)?;
            frontend::sync(&mut conn.wbuf);
        }
        if let Err(e) = conn.flush().await {
            // Nothing reached the server, so it is safe to send again on a new connection.
            if retry && idle {
                drop(conn);
                return Box::pin(self.run_statement(sql, ctx, simple, false)).await;
            }
            return Err(self.lost_running(&mut conn, e.into()));
        }
        // Counted once sent, whether or not it succeeds: a setting the server took is never missed.
        conn.session.extend(session_state(sql));

        let t0 = Instant::now();
        let token = ctx.cancel_token().clone();
        let mut cancel_sent = false;
        let mut writer: Option<RowWriter> = None;
        let mut pending: Option<Vec<ColumnMeta>> = None;
        let mut decs: Vec<Decode> = Vec::new();
        let mut accepting = true;
        let mut more = false;
        let mut error: Option<DbError> = None;
        let mut answered = false;

        loop {
            let msg = tokio::select! {
                biased;
                m = conn.read() => m,
                _ = token.cancelled(), if !cancel_sent => {
                    cancel_sent = true;
                    self.cancel_main();
                    continue;
                }
            };
            let msg = match msg {
                Ok(m) => {
                    answered = true;
                    m
                }
                Err(e) => {
                    if let Some(w) = writer.take() {
                        w.finish(false);
                    }
                    // No answer at all: the connection was most likely gone before the statement arrived (a
                    // reset, or a close the computer missed while asleep). Only a statement that reads is sent
                    // again: one that writes may have run.
                    if retry && idle && !answered && !cancel_sent && reads_only(sql) {
                        conn.broken = true;
                        drop(conn);
                        return Box::pin(self.run_statement(sql, ctx, simple, false)).await;
                    }
                    return Err(self.lost_running(&mut conn, e));
                }
            };
            match msg {
                Message::DataRow(row) => {
                    if let Some(cols) = pending.take() {
                        writer = Some(ctx.rows(cols));
                    }
                    let Some(w) = writer.as_mut() else { continue };
                    if !accepting {
                        more = true;
                        continue;
                    }
                    let buf = row.buffer();
                    let mut ranges = row.ranges();
                    let mut i = 0;
                    while let Some(r) = ranges.next()? {
                        let col = w.col(i);
                        match r {
                            None => col.push_null(),
                            Some(r) => {
                                let v = &buf[r];
                                match decs[i] {
                                    Decode::Int => match parse_i64(v) {
                                        Some(x) => col.push_i64(x),
                                        None => col.push_text_bytes(v),
                                    },
                                    Decode::Float => {
                                        match std::str::from_utf8(v).ok().and_then(|s| s.parse::<f64>().ok()) {
                                            Some(f) => col.push_f64(f),
                                            None => col.push_text_bytes(v),
                                        }
                                    }
                                    Decode::Bool => col.push_bool(v.first() == Some(&b't')),
                                    Decode::Bytea => match decode_bytea(v) {
                                        Some(b) => col.push_bytes(&b),
                                        None => col.push_text_bytes(v),
                                    },
                                    Decode::Text => col.push_text_bytes(v),
                                }
                            }
                        }
                        i += 1;
                    }
                    if !w.end_row() {
                        accepting = false;
                        if ctx.is_cancelled() && !cancel_sent {
                            cancel_sent = true;
                            self.cancel_main();
                        }
                        // Over the simple protocol (several commands in one string) the server cannot be told
                        // to stop at the limit; rows past it are read and dropped so later commands still run.
                    }
                }
                Message::RowDescription(desc) => {
                    if let Some(w) = writer.take() {
                        w.finish(more);
                    }
                    let (cols, d) = self.columns_for(&desc).await?;
                    decs = d;
                    // The result is shown once a row arrives or the statement completes, so a statement that
                    // fails before producing rows shows only its error.
                    pending = Some(cols);
                    accepting = true;
                    more = false;
                }
                Message::PortalSuspended => {
                    if let Some(cols) = pending.take() {
                        writer = Some(ctx.rows(cols));
                    }
                    more = true;
                    if let Some(w) = writer.take() {
                        w.finish(true);
                    }
                }
                Message::CommandComplete(c) => {
                    let tag = c.tag().unwrap_or("").to_string();
                    if let Some(cols) = pending.take() {
                        writer = Some(ctx.rows(cols));
                    }
                    if let Some(w) = writer.take() {
                        // Stopped early by the limit while rows were still coming.
                        let cut = more && w.is_full();
                        w.finish(cut);
                    } else {
                        ctx.done(affected_rows(&tag), Some(tag.clone()), t0.elapsed());
                    }
                    if is_ddl(&tag) {
                        self.tables.lock().clear();
                    }
                }
                Message::EmptyQueryResponse => {
                    ctx.done(None, Some("Empty statement".into()), t0.elapsed());
                }
                Message::NoData
                | Message::ParseComplete
                | Message::BindComplete
                | Message::ParameterDescription(_)
                | Message::CloseComplete => {}
                Message::NoticeResponse(n) => ctx.notice(notice_text(n.fields())),
                Message::ParameterStatus(p) => {
                    if let (Ok(k), Ok(v)) = (p.name(), p.value()) {
                        conn.params.insert(k.to_string(), v.to_string());
                    }
                }
                Message::ErrorResponse(e) => {
                    pending = None;
                    if let Some(w) = writer.take() {
                        w.finish(false);
                    }
                    if error.is_none() {
                        error = Some(error_from_fields(e.fields()));
                    }
                }
                Message::CopyInResponse(_) => {
                    frontend::copy_fail(
                        "COPY FROM STDIN is not supported here; use COPY FROM a server file or psql",
                        &mut conn.wbuf,
                    )?;
                    conn.flush().await?;
                }
                Message::CopyOutResponse(_) => {
                    writer = Some(ctx.rows(vec![ColumnMeta::text("copy")]));
                    accepting = true;
                }
                Message::CopyData(d) => {
                    if let Some(w) = writer.as_mut()
                        && accepting
                    {
                        let data = d.data();
                        let line = data.strip_suffix(b"\n").unwrap_or(data);
                        w.col(0).push_text_bytes(line);
                        if !w.end_row() {
                            accepting = false;
                        }
                    }
                }
                Message::CopyDone => {
                    if let Some(w) = writer.take() {
                        w.finish(false);
                    }
                }
                Message::ReadyForQuery(r) => {
                    conn.tx_status = r.status();
                    self.in_tx.store(r.status() != b'I', Ordering::Release);
                    break;
                }
                _ => {}
            }
        }
        if let Some(w) = writer.take() {
            w.finish(more);
        }
        if error.is_none() && discards_all(sql) {
            conn.session.clear();
        }
        match error {
            Some(mut e) => {
                if !simple && several_statements(&e) {
                    drop(conn);
                    return Box::pin(self.run_statement(sql, ctx, true, retry)).await;
                }
                if e.position.is_none()
                    && let Some(at) = e.detail.as_deref().and_then(|d| caret_position(sql, d))
                {
                    // The editor marks the spot; the caret drawing would not line up in a proportional font.
                    e.position = Some(at);
                    e.detail = None;
                }
                Err(e.into())
            }
            None => Ok(()),
        }
    }

    async fn details(&self, t: &TableRef) -> anyhow::Result<TableDetails> {
        let schema = t.schema.clone().unwrap_or_else(|| "public".into());
        let rows = self
            .meta_query(&format!(
                "SELECT c.oid::text, c.relkind::text, c.reltuples::bigint::text, obj_description(c.oid, 'pg_class'), \
                 pg_get_userbyid(c.relowner), pg_size_pretty(pg_total_relation_size(c.oid)), \
                 CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {} AND c.relname = {}",
                lit(&schema),
                lit(&t.name)
            ))
            .await?;
        let Some(r) = rows.first() else { bail!("{} not found", t.display()) };
        let g = |i: usize| r.get(i).cloned().flatten();
        let oid = g(0).unwrap_or_default();
        let relkind = g(1).unwrap_or_default();
        let kind = match relkind.as_str() {
            "v" => ObjectKind::View,
            "m" => ObjectKind::MaterializedView,
            "f" => ObjectKind::ForeignTable,
            "S" => ObjectKind::Sequence,
            _ => ObjectKind::Table,
        };
        let mut d = TableDetails {
            table: TableRef::new(Some(&schema), t.name.clone()),
            kind: Some(kind),
            row_estimate: g(2).and_then(|s| s.parse::<i64>().ok()).filter(|n| *n >= 0).map(|n| n as u64),
            comment: g(3),
            ..Default::default()
        };
        if let Some(owner) = g(4) {
            d.extra.push(("Owner".into(), owner));
        }
        if let Some(size) = g(5) {
            d.extra.push(("Total size".into(), size));
        }
        let partkey = g(6);
        if let Some(pk) = &partkey {
            d.extra.push(("Partitioned by".into(), pk.clone()));
        }

        let cols = self
            .meta_query(&format!(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull::text, pg_get_expr(ad.adbin, ad.adrelid), \
                 a.attidentity::text, a.attgenerated::text, col_description(a.attrelid, a.attnum), a.atttypid::text, t.typcategory::text, \
                 coalesce((SELECT k.ord FROM pg_index i, unnest(i.indkey::int2[]) WITH ORDINALITY k(n, ord) WHERE i.indrelid = a.attrelid AND i.indisprimary AND k.n = a.attnum), 0)::text \
                 FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
                 LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
                 WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
            ))
            .await?;
        let mut pk: Vec<(u32, String)> = Vec::new();
        for r in cols {
            let g = |i: usize| r.get(i).cloned().flatten();
            let name = g(0).unwrap_or_default();
            let data_type = g(1).unwrap_or_default();
            let type_oid: u32 = g(7).and_then(|s| s.parse().ok()).unwrap_or(0);
            let kind = builtin(type_oid).map(|(_, k)| k).unwrap_or_else(|| {
                if data_type.ends_with("[]") { ValueKind::Other } else { kind_for_category(&g(8).unwrap_or_default()) }
            });
            let identity = g(4).unwrap_or_default();
            let generated = g(5).unwrap_or_default();
            let default = g(3);
            let mut extra = None;
            let mut read_only = false;
            let mut default_shown = default.clone();
            match identity.as_str() {
                "a" => {
                    extra = Some("identity (always)".to_string());
                    read_only = true;
                }
                "d" => extra = Some("identity (by default)".to_string()),
                _ => {}
            }
            if generated == "s" {
                extra = Some(format!("generated: {}", default.clone().unwrap_or_default()));
                default_shown = None;
                read_only = true;
            }
            let pkpos: u32 = g(9).and_then(|s| s.parse().ok()).unwrap_or(0);
            if pkpos > 0 {
                pk.push((pkpos, name.clone()));
            }
            d.columns.push(ColumnInfo {
                name,
                data_type,
                kind,
                nullable: g(2).as_deref() != Some("true"),
                default: default_shown,
                pk: if pkpos > 0 { Some(pkpos) } else { None },
                extra,
                read_only,
                comment: g(6),
            });
        }
        pk.sort();
        d.primary_key = pk.into_iter().map(|(_, n)| n).collect();
        if self.flavor == Flavor::Cockroach {
            self.cockroach_details(&mut d).await;
        }

        if matches!(kind, ObjectKind::Table | ObjectKind::MaterializedView | ObjectKind::ForeignTable) {
            let idx = self
                .meta_query(&format!(
                    "SELECT ic.relname, i.indisunique::text, i.indisprimary::text, am.amname, pg_get_indexdef(i.indexrelid), \
                     (SELECT string_agg(coalesce(a.attname, pg_get_indexdef(i.indexrelid, k.ord::int, true)), chr(31) ORDER BY k.ord) \
                        FROM unnest(i.indkey::int2[]) WITH ORDINALITY k(n, ord) LEFT JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n) \
                     FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_am am ON am.oid = ic.relam \
                     WHERE i.indrelid = {oid} ORDER BY i.indisprimary DESC, ic.relname"
                ))
                .await?;
            for r in idx {
                let g = |i: usize| r.get(i).cloned().flatten();
                d.indexes.push(IndexInfo {
                    name: g(0).unwrap_or_default(),
                    unique: g(1).as_deref() == Some("true"),
                    primary: g(2).as_deref() == Some("true"),
                    method: g(3),
                    definition: g(4),
                    columns: g(5).map(|s| s.split('\u{1f}').map(str::to_string).collect()).unwrap_or_default(),
                });
            }
            let fks = self
                .meta_query(&format!(
                    "SELECT con.conname, \
                     (SELECT string_agg(a.attname, chr(31) ORDER BY k.ord) FROM unnest(con.conkey) WITH ORDINALITY k(n, ord) JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.n), \
                     fn.nspname, fc.relname, \
                     (SELECT string_agg(a.attname, chr(31) ORDER BY k.ord) FROM unnest(con.confkey) WITH ORDINALITY k(n, ord) JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.n), \
                     con.confupdtype::text, con.confdeltype::text \
                     FROM pg_constraint con JOIN pg_class fc ON fc.oid = con.confrelid JOIN pg_namespace fn ON fn.oid = fc.relnamespace \
                     WHERE con.conrelid = {oid} AND con.contype = 'f' ORDER BY con.conname"
                ))
                .await?;
            for r in fks {
                let g = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                let action = |c: &str| match c {
                    "a" => "NO ACTION",
                    "r" => "RESTRICT",
                    "c" => "CASCADE",
                    "n" => "SET NULL",
                    "d" => "SET DEFAULT",
                    _ => "",
                };
                d.foreign_keys.push(ForeignKeyInfo {
                    name: g(0),
                    columns: g(1).split('\u{1f}').map(str::to_string).collect(),
                    ref_table: TableRef::new(Some(&g(2)), g(3)),
                    ref_columns: g(4).split('\u{1f}').map(str::to_string).collect(),
                    on_update: Some(action(&g(5)).to_string()),
                    on_delete: Some(action(&g(6)).to_string()),
                });
            }
        }
        let trg = self
            .meta_query(&format!(
                "SELECT t.tgname, pg_get_triggerdef(t.oid, true) FROM pg_trigger t WHERE t.tgrelid = {oid} AND NOT t.tgisinternal ORDER BY t.tgname"
            ))
            .await?;
        for r in trg {
            let g = |i: usize| r.get(i).cloned().flatten();
            let def = g(1);
            let timing = def.as_deref().and_then(trigger_timing);
            d.triggers.push(TriggerInfo { name: g(0).unwrap_or_default(), timing, definition: def });
        }
        d.ddl = Some(self.ddl(&d, &oid, &relkind, partkey.as_deref()).await.unwrap_or_default());
        Ok(d)
    }

    /// CockroachDB: hidden columns (the `rowid` it adds to a table without a primary key, the shard of a
    /// hash-sharded key) are left out of `SELECT *`, so they come off the column list and the key; a key
    /// that was only `rowid` is used the way SQLite's rowid is. Row estimates come from its statistics, as
    /// it keeps none in `pg_class`.
    async fn cockroach_details(&self, d: &mut TableDetails) {
        let schema = d.table.schema.clone().unwrap_or_else(|| "public".into());
        let hidden: Vec<String> = self
            .meta_query(&format!(
                "SELECT column_name FROM information_schema.columns WHERE table_catalog = current_database() \
                 AND table_schema = {} AND table_name = {} AND is_hidden = 'YES'",
                lit(&schema),
                lit(&d.table.name)
            ))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        if !hidden.is_empty() {
            d.columns.retain(|c| !hidden.contains(&c.name));
            let hidden_key: Vec<String> = d.primary_key.iter().filter(|k| hidden.contains(k)).cloned().collect();
            d.primary_key.retain(|k| !hidden.contains(k));
            if d.primary_key.is_empty() && hidden_key.len() == 1 {
                d.rowid = hidden_key.into_iter().next();
            }
        }
        if d.row_estimate.is_none() {
            d.row_estimate = self.cockroach_estimates(&schema, Some(&d.table.name)).await.into_values().next();
        }
    }

    /// Row estimates by table from CockroachDB's statistics (`SHOW TABLES`). It says 0 for a table it has
    /// no statistics for yet (they are gathered a little after the table fills), so 0 counts as unknown.
    async fn cockroach_estimates(&self, schema: &str, table: Option<&str>) -> HashMap<String, u64> {
        let Some(db) = self.info.database.as_deref().filter(|d| !d.is_empty()) else { return HashMap::new() };
        let sql = format!(
            "SELECT table_name, estimated_row_count::text FROM [SHOW TABLES FROM {}.{}]{}",
            Dialect::Postgres.ident(db),
            Dialect::Postgres.ident(schema),
            table.map(|t| format!(" WHERE table_name = {}", lit(t))).unwrap_or_default()
        );
        self.meta_query(&sql)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|r| {
                let name = r.first().cloned().flatten()?;
                let n: u64 = r.get(1).cloned().flatten()?.parse().ok()?;
                (n > 0).then_some((name, n))
            })
            .collect()
    }

    /// CockroachDB's own `SHOW CREATE` for a table, view or sequence (its `pg_get_viewdef` can answer for
    /// another schema's view of the same name).
    async fn show_create(&self, name: &str) -> anyhow::Result<String> {
        let rows = self.meta_query(&format!("SHOW CREATE {name}")).await?;
        let ddl = rows.first().and_then(|r| r.get(1).cloned().flatten()).unwrap_or_default();
        Ok(ddl.trim_end().to_string())
    }

    async fn ddl(&self, d: &TableDetails, oid: &str, relkind: &str, partkey: Option<&str>) -> anyhow::Result<String> {
        let name = Dialect::Postgres.qualified(&d.table);
        if self.flavor == Flavor::Cockroach {
            return self.show_create(&name).await;
        }
        if relkind == "v" || relkind == "m" {
            let rows = self.meta_query(&format!("SELECT pg_get_viewdef({oid}, true)")).await?;
            let body = rows.first().and_then(|r| r.first().cloned().flatten()).unwrap_or_default();
            let kw = if relkind == "m" { "MATERIALIZED VIEW" } else { "VIEW" };
            return Ok(format!("CREATE {kw} {name} AS\n{}", body.trim_end()));
        }
        let mut lines: Vec<String> = Vec::new();
        for c in &d.columns {
            let mut l = format!("    {} {}", Dialect::Postgres.ident(&c.name), c.data_type);
            if let Some(e) = &c.extra {
                if e.starts_with("identity (always)") {
                    l.push_str(" GENERATED ALWAYS AS IDENTITY");
                } else if e.starts_with("identity (by default)") {
                    l.push_str(" GENERATED BY DEFAULT AS IDENTITY");
                } else if let Some(expr) = e.strip_prefix("generated: ") {
                    l.push_str(&format!(" GENERATED ALWAYS AS ({expr}) STORED"));
                }
            }
            if !c.nullable {
                l.push_str(" NOT NULL");
            }
            if let Some(def) = &c.default {
                l.push_str(&format!(" DEFAULT {def}"));
            }
            lines.push(l);
        }
        let cons = self
            .meta_query(&format!(
                "SELECT conname, pg_get_constraintdef(oid, true) FROM pg_constraint WHERE conrelid = {oid} AND contype IN ('p','u','f','c','x') \
                 ORDER BY CASE contype WHEN 'p' THEN 0 WHEN 'u' THEN 1 WHEN 'c' THEN 2 WHEN 'f' THEN 3 ELSE 4 END, conname"
            ))
            .await?;
        for r in cons {
            let g = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            lines.push(format!("    CONSTRAINT {} {}", Dialect::Postgres.ident(&g(0)), g(1)));
        }
        let mut out = format!("CREATE TABLE {name} (\n{}\n)", lines.join(",\n"));
        if let Some(pk) = partkey {
            out.push_str(&format!(" PARTITION BY {pk}"));
        }
        out.push_str(";\n");
        let idx = self
            .meta_query(&format!(
                "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i WHERE i.indrelid = {oid} \
                 AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid) ORDER BY 1"
            ))
            .await?;
        for r in idx {
            if let Some(Some(def)) = r.first() {
                out.push_str(&format!("{def};\n"));
            }
        }
        if let Some(c) = &d.comment {
            out.push_str(&format!("COMMENT ON TABLE {name} IS {};\n", lit(c)));
        }
        for c in &d.columns {
            if let Some(cm) = &c.comment {
                out.push_str(&format!(
                    "COMMENT ON COLUMN {name}.{} IS {};\n",
                    Dialect::Postgres.ident(&c.name),
                    lit(cm)
                ));
            }
        }
        Ok(out.trim_end().to_string())
    }
}

/// What a run is told when the statement connection had to be opened again, and nothing it depends on was lost.
const RECONNECTED: &str = "The connection to the server had been closed, so Sagittarion connected again.";

/// The error for a statement connection lost with a transaction, or with session state that later statements may
/// depend on; `None` when neither was lost. `running`: it failed under a statement, and the next one reconnects
/// (else it was found lost before one, and has been opened again).
fn lost_message(in_tx: bool, session: &BTreeSet<String>, running: bool) -> Option<String> {
    let names = list(session.iter().map(String::as_str));
    Some(match (in_tx, session.is_empty(), running) {
        (false, true, _) => return None,
        (true, true, false) => "The connection to the server was lost, and the open transaction with it: the server \
                                rolled it back. Sagittarion connected again; run the transaction again from its start"
            .into(),
        (true, true, true) => "The connection to the server was lost, and the open transaction with it: the server \
                               rolled it back. The next statement reconnects; run the transaction again from its start"
            .into(),
        (false, false, false) => format!(
            "The connection to the server was lost, and the session's {names} with it. Sagittarion connected again \
             but did not run the statement, since it could do something different in a new session: set up {names} \
             again, then run it"
        ),
        (false, false, true) => format!(
            "The connection to the server was lost while the statement ran, so it may or may not have taken effect, \
             and the session's {names} went with it. The next statement reconnects; set up {names} again first"
        ),
        (true, false, running) => format!(
            "The connection to the server was lost, and the open transaction (the server rolled it back) and the \
             session's {names} with it. {} set up {names} again, then run the transaction again from its start",
            if running { "The next statement reconnects;" } else { "Sagittarion connected again;" }
        ),
    })
}

/// "a, b and c".
fn list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.collect();
    match names.split_last() {
        None => String::new(),
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// Past leading blanks, comments and parentheses, to the first word of a statement.
fn skip_lead(sql: &str) -> &str {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        if let Some(r) = rest.strip_prefix("--") {
            rest = r.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map_or("", |(_, after)| after);
        } else {
            return rest;
        }
    }
}

/// The words of `sql`, upper case; a dotted name (`pg_catalog.set_config`, `myapp.user_id`) is one word.
fn words(sql: &str) -> Vec<String> {
    sql.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .collect()
}

/// What `sql` leaves in the session that later statements may depend on, by name: settings made with SET or
/// set_config (a role, a search_path), temporary tables, session advisory locks, the database chosen with USE
/// (CockroachDB). Empty for most statements. Conservative: a word inside a string or comment can count.
/// Settings that end with the transaction (SET LOCAL, SET TRANSACTION) or only change speed, time limits or
/// logging do not count, nor do prepared statements and cursors, which fail by name when they are gone.
fn session_state(sql: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for stmt in sql.split(';') {
        let w = words(skip_lead(stmt));
        let at = |i: usize| w.get(i).map_or("", String::as_str);
        let setting = |name: &str, next: &str| match name {
            "ROLE" => "role".to_string(),
            "SCHEMA" | "SEARCH_PATH" => "search_path".into(),
            "TIMEZONE" => "time zone".into(),
            "TIME" if next == "ZONE" => "time zone".into(),
            "NAMES" => "client_encoding".into(),
            "SESSION" if next == "AUTHORIZATION" => "session user".into(),
            "SESSION" if next == "CHARACTERISTICS" => "transaction defaults".into(),
            name => name.to_ascii_lowercase(),
        };
        match at(0) {
            "SET" => {
                let name = match at(1) {
                    "" | "LOCAL" | "TRANSACTION" | "CONSTRAINTS" | "CLUSTER" => None,
                    "SESSION" if !matches!(at(2), "AUTHORIZATION" | "CHARACTERISTICS" | "") => {
                        Some(setting(at(2), at(3)))
                    }
                    name => Some(setting(name, at(2))),
                };
                if let Some(name) = name.filter(|n| !changes_nothing_done(n)) {
                    out.insert(name);
                }
            }
            "CREATE" if w.iter().take(5).any(|x| x == "TEMP" || x == "TEMPORARY") => {
                out.insert("temporary tables".into());
            }
            "USE" if !at(1).is_empty() => {
                out.insert("database".into());
            }
            _ => {}
        }
        for (i, x) in w.iter().enumerate() {
            let next = w.get(i + 1).map_or("", String::as_str);
            match x.rsplit('.').next().unwrap_or("") {
                "INTO" if matches!(next, "TEMP" | "TEMPORARY") => {
                    out.insert("temporary tables".into());
                }
                "SET_CONFIG" => {
                    out.insert("settings made with set_config".into());
                }
                "PG_ADVISORY_LOCK"
                | "PG_ADVISORY_LOCK_SHARED"
                | "PG_TRY_ADVISORY_LOCK"
                | "PG_TRY_ADVISORY_LOCK_SHARED" => {
                    out.insert("advisory locks".into());
                }
                _ => {}
            }
        }
    }
    out
}

/// Settings that change how fast a statement runs, how long it may take or what is logged, but not what it
/// does or returns: losing them is not worth stopping the next statement for.
fn changes_nothing_done(setting: &str) -> bool {
    const NAMES: &[&str] = &[
        "application_name",
        "client_min_messages",
        "statement_timeout",
        "lock_timeout",
        "idle_in_transaction_session_timeout",
        "idle_session_timeout",
        "transaction_timeout",
        "work_mem",
        "maintenance_work_mem",
        "hash_mem_multiplier",
        "temp_buffers",
        "effective_cache_size",
        "effective_io_concurrency",
        "random_page_cost",
        "seq_page_cost",
        "jit",
        "plan_cache_mode",
        "join_collapse_limit",
        "from_collapse_limit",
        "default_statistics_target",
    ];
    const PREFIXES: &[&str] = &["enable_", "max_parallel_", "parallel_", "cpu_", "geqo", "jit_", "log_", "track_"];
    NAMES.contains(&setting) || PREFIXES.iter().any(|p| setting.starts_with(p))
}

/// Whether `sql` is DISCARD ALL, which leaves the session as new.
fn discards_all(sql: &str) -> bool {
    let w = words(skip_lead(sql));
    w.len() == 2 && w[0] == "DISCARD" && w[1] == "ALL"
}

/// How long to wait for the rest of an abandoned statement's answer before replacing the connection.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a statement only reads, so that sending it again after a lost connection cannot apply anything
/// twice. Conservative: any word that could write (even inside a string or comment) says no.
fn reads_only(sql: &str) -> bool {
    let first: String = skip_lead(sql).chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    if !matches!(first.to_ascii_uppercase().as_str(), "SELECT" | "WITH" | "SHOW" | "TABLE" | "VALUES" | "EXPLAIN") {
        return false;
    }
    let words: Vec<String> = sql
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .collect();
    const WRITES: &[&str] = &[
        "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "INTO", "ANALYZE", "ANALYSE", "NEXTVAL", "SETVAL", "CALL",
        "LOCK",
    ];
    !words.iter().any(|w| WRITES.contains(&w.as_str()))
}

/// The server refused a prepared statement because the text holds several; the simple protocol runs them.
fn several_statements(e: &DbError) -> bool {
    // PostgreSQL: "cannot insert multiple commands into a prepared statement".
    (e.code.as_deref() == Some("42601") && e.message.contains("multiple commands"))
        // CockroachDB: "prepared statement had 2 statements, expected 1".
        || (e.message.starts_with("prepared statement had ") && e.message.ends_with("statements, expected 1"))
}

fn affected_rows(tag: &str) -> Option<u64> {
    let mut parts = tag.split_whitespace();
    let verb = parts.next()?;
    match verb {
        "INSERT" | "UPDATE" | "DELETE" | "SELECT" | "MERGE" | "COPY" | "FETCH" | "MOVE" => {
            tag.rsplit(' ').next()?.parse().ok()
        }
        _ => None,
    }
}

fn is_ddl(tag: &str) -> bool {
    tag.starts_with("ALTER") || tag.starts_with("DROP") || tag.starts_with("CREATE")
}

fn trigger_timing(def: &str) -> Option<String> {
    // "CREATE TRIGGER name BEFORE INSERT OR UPDATE ON ..."
    let up = def.to_ascii_uppercase();
    let start = ["BEFORE ", "AFTER ", "INSTEAD OF "].iter().filter_map(|k| up.find(k)).min()?;
    let end = up[start..].find(" ON ")? + start;
    Some(def[start..end].to_string())
}

/// "CockroachDB 26.4.2" from the `crdb_version` it reports ("CockroachDB CCL v26.4.2 (aarch64-…)").
fn cockroach_version(reported: &str) -> String {
    match reported
        .split_whitespace()
        .find_map(|w| w.strip_prefix('v').filter(|v| v.starts_with(|c: char| c.is_ascii_digit())))
    {
        Some(v) => format!("CockroachDB {v}"),
        None => "CockroachDB".to_string(),
    }
}

/// CockroachDB puts no position on a syntax error; its detail shows the statement up to the failing line
/// and a caret under the spot (counted in bytes). The 1-based character position in `sql`, when the
/// detail is that and matches the statement.
fn caret_position(sql: &str, detail: &str) -> Option<usize> {
    let shown = detail.strip_prefix("source SQL:\n")?;
    let (lines, caret) = shown.trim_end_matches('\n').rsplit_once('\n')?;
    let column = caret.strip_suffix('^').filter(|pad| pad.bytes().all(|b| b == b' '))?.len();
    let line_start = lines.rfind('\n').map_or(0, |i| i + 1);
    let offset = line_start + column;
    if !sql.starts_with(lines) || offset > sql.len() || !sql.is_char_boundary(offset) {
        return None;
    }
    Some(sql[..offset].chars().count() + 1)
}

#[async_trait]
impl Driver for PgDriver {
    fn kind(&self) -> DbKind {
        self.kind
    }

    fn info(&self) -> ServerInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Postgres,
            object_kinds: [
                ObjectKind::Table,
                ObjectKind::View,
                ObjectKind::MaterializedView,
                ObjectKind::ForeignTable,
                ObjectKind::Function,
                ObjectKind::Procedure,
                ObjectKind::Sequence,
                ObjectKind::Type,
                ObjectKind::Index,
                ObjectKind::Trigger,
            ]
            .into_iter()
            // CockroachDB has no foreign tables.
            .filter(|k| self.flavor == Flavor::Postgres || *k != ObjectKind::ForeignTable)
            .collect(),
            edit: !self.info.read_only,
            transactions: true,
            explain: Some("EXPLAIN "),
            sql_filter: true,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        let rows = self
            .meta_query(
                "WITH rel AS (SELECT relnamespace AS ns, \
                   count(*) FILTER (WHERE relkind IN ('r','p')) AS t, count(*) FILTER (WHERE relkind = 'v') AS v, \
                   count(*) FILTER (WHERE relkind = 'm') AS m, count(*) FILTER (WHERE relkind = 'f') AS f, \
                   count(*) FILTER (WHERE relkind = 'S') AS s, count(*) FILTER (WHERE relkind IN ('i','I')) AS i \
                   FROM pg_class WHERE NOT coalesce(relispartition, false) GROUP BY relnamespace), \
                 fn AS (SELECT pronamespace AS ns, count(*) FILTER (WHERE prokind <> 'p') AS f, count(*) FILTER (WHERE prokind = 'p') AS p \
                   FROM pg_proc GROUP BY pronamespace), \
                 tg AS (SELECT c.relnamespace AS ns, count(*) AS n FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
                   WHERE NOT t.tgisinternal GROUP BY 1), \
                 ty AS (SELECT typnamespace AS ns, count(*) AS n FROM pg_type t WHERE t.typtype IN ('e','c','d','r','m') \
                   AND (t.typrelid = 0 OR (SELECT relkind FROM pg_class WHERE oid = t.typrelid) = 'c') \
                   AND NOT EXISTS (SELECT 1 FROM pg_type el WHERE el.oid = t.typelem AND el.typarray = t.oid) GROUP BY 1) \
                 SELECT n.nspname, coalesce(rel.t,0)::text, coalesce(rel.v,0)::text, coalesce(rel.m,0)::text, coalesce(rel.f,0)::text, \
                   coalesce(fn.f,0)::text, coalesce(fn.p,0)::text, coalesce(rel.s,0)::text, coalesce(ty.n,0)::text, \
                   coalesce(rel.i,0)::text, coalesce(tg.n,0)::text \
                 FROM pg_namespace n LEFT JOIN rel ON rel.ns = n.oid LEFT JOIN fn ON fn.ns = n.oid \
                 LEFT JOIN tg ON tg.ns = n.oid LEFT JOIN ty ON ty.ns = n.oid \
                 WHERE n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
                 ORDER BY n.nspname",
            )
            .await?;
        let default =
            self.meta_query("SELECT current_schema()").await?.first().and_then(|r| r.first().cloned().flatten());
        let kinds = [
            ObjectKind::Table,
            ObjectKind::View,
            ObjectKind::MaterializedView,
            ObjectKind::ForeignTable,
            ObjectKind::Function,
            ObjectKind::Procedure,
            ObjectKind::Sequence,
            ObjectKind::Type,
            ObjectKind::Index,
            ObjectKind::Trigger,
        ];
        let mut schemas: Vec<SchemaSummary> = rows
            .into_iter()
            .map(|r| {
                let name = r.first().cloned().flatten().unwrap_or_default();
                let counts = kinds
                    .iter()
                    .enumerate()
                    .map(|(i, k)| (*k, r.get(i + 1).cloned().flatten().and_then(|s| s.parse().ok())))
                    .collect();
                SchemaSummary { system: self.flavor.system_schema(&name), name, counts }
            })
            .collect();
        // Default schema first, then user schemas, then system ones.
        schemas.sort_by_key(|s| (Some(&s.name) != default.as_ref(), s.system, s.name.clone()));
        Ok(Catalog { schemas, default_schema: default, flat: false })
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        let schema = req.schema.clone().unwrap_or_else(|| "public".into());
        let ns = format!("(SELECT oid FROM pg_namespace WHERE nspname = {})", lit(&schema));
        let filter = req
            .filter
            .as_deref()
            .filter(|f| !f.is_empty())
            .map(|f| {
                format!(
                    " AND {{col}} ILIKE {}",
                    lit(&format!("%{}%", f.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")))
                )
            })
            .unwrap_or_default();
        let limit = req.limit.map(|l| format!(" LIMIT {l}")).unwrap_or_default();
        let kind = req.kind.unwrap_or(ObjectKind::Table);
        let rel = |kinds: &str| {
            format!(
                "SELECT c.relname, c.reltuples::bigint::text, d.description, NULL FROM pg_class c \
                 LEFT JOIN pg_description d ON d.objoid = c.oid AND d.classoid = 'pg_class'::regclass AND d.objsubid = 0 \
                 WHERE c.relnamespace = {ns} AND c.relkind IN ({kinds}) AND NOT coalesce(c.relispartition, false){} ORDER BY c.relname{limit}",
                filter.replace("{col}", "c.relname")
            )
        };
        let sql = match kind {
            ObjectKind::Table => rel("'r','p'"),
            ObjectKind::View => rel("'v'"),
            ObjectKind::MaterializedView => rel("'m'"),
            ObjectKind::ForeignTable => rel("'f'"),
            ObjectKind::Sequence => rel("'S'"),
            ObjectKind::Index => format!(
                "SELECT ic.relname, NULL, NULL, tc.relname FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid \
                 JOIN pg_class tc ON tc.oid = i.indrelid WHERE ic.relnamespace = {ns}{} ORDER BY ic.relname{limit}",
                filter.replace("{col}", "ic.relname")
            ),
            ObjectKind::Trigger => format!(
                "SELECT t.tgname, NULL, NULL, c.relname FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
                 WHERE c.relnamespace = {ns} AND NOT t.tgisinternal{} ORDER BY t.tgname{limit}",
                filter.replace("{col}", "t.tgname")
            ),
            ObjectKind::Function | ObjectKind::Procedure => format!(
                "SELECT p.proname, NULL, d.description, pg_get_function_identity_arguments(p.oid), \
                 pg_get_function_result(p.oid), l.lanname FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang \
                 LEFT JOIN pg_description d ON d.objoid = p.oid AND d.classoid = 'pg_proc'::regclass \
                 WHERE p.pronamespace = {ns} AND p.prokind {} 'p'{} ORDER BY p.proname, 4{limit}",
                if kind == ObjectKind::Procedure { "=" } else { "<>" },
                filter.replace("{col}", "p.proname")
            ),
            ObjectKind::Type => format!(
                "SELECT t.typname, NULL, d.description, CASE t.typtype WHEN 'e' THEN 'enum' WHEN 'c' THEN 'composite' \
                 WHEN 'd' THEN 'domain' WHEN 'r' THEN 'range' WHEN 'm' THEN 'multirange' END FROM pg_type t \
                 LEFT JOIN pg_description d ON d.objoid = t.oid AND d.classoid = 'pg_type'::regclass \
                 WHERE t.typnamespace = {ns} AND t.typtype IN ('e','c','d','r','m') \
                 AND (t.typrelid = 0 OR (SELECT relkind FROM pg_class WHERE oid = t.typrelid) = 'c') \
                 AND NOT EXISTS (SELECT 1 FROM pg_type el WHERE el.oid = t.typelem AND el.typarray = t.oid){} ORDER BY t.typname{limit}",
                filter.replace("{col}", "t.typname")
            ),
            _ => return Ok(Vec::new()),
        };
        let rows = self.meta_query(&sql).await?;
        let estimates = if self.flavor == Flavor::Cockroach && matches!(kind, ObjectKind::Table) {
            self.cockroach_estimates(&schema, None).await
        } else {
            HashMap::new()
        };
        Ok(rows
            .into_iter()
            .map(|r| {
                let g = |i: usize| r.get(i).cloned().flatten();
                let mut o = ObjectSummary::new(kind, Some(&schema), g(0).unwrap_or_default());
                o.comment = g(2);
                match kind {
                    ObjectKind::Index | ObjectKind::Trigger => o.table = g(3),
                    ObjectKind::Function | ObjectKind::Procedure => {
                        let args = g(3).unwrap_or_default();
                        o.detail = Some(match g(4) {
                            Some(ret) if kind == ObjectKind::Function => format!("({args}) → {ret}"),
                            _ => format!("({args})"),
                        });
                    }
                    ObjectKind::Type => o.detail = g(3),
                    _ => {
                        o.row_estimate = g(1)
                            .and_then(|s| s.parse::<i64>().ok())
                            .filter(|n| *n >= 0)
                            .map(|n| n as u64)
                            .or_else(|| estimates.get(&o.name).copied())
                    }
                }
                o
            })
            .collect())
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        self.details(table).await
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        let schema = obj.schema.clone().unwrap_or_else(|| "public".into());
        let ns = format!("(SELECT oid FROM pg_namespace WHERE nspname = {})", lit(&schema));
        let sql = match obj.kind {
            Some(ObjectKind::Function) | Some(ObjectKind::Procedure) => {
                let args = obj.detail.as_deref().unwrap_or("()");
                let args =
                    args.split(") →").next().unwrap_or(args).trim().trim_start_matches('(').trim_end_matches(')');
                format!(
                    "SELECT pg_get_functiondef(p.oid) FROM pg_proc p WHERE p.pronamespace = {ns} AND p.proname = {} \
                     AND pg_get_function_identity_arguments(p.oid) = {} LIMIT 1",
                    lit(&obj.name),
                    lit(args)
                )
            }
            Some(ObjectKind::Trigger) => {
                // The trigger, written to replace itself (in place on 14 and later, else by dropping it first),
                // after the function it runs, which is where its body lives.
                let sql = format!(
                    "SELECT CASE WHEN current_setting('server_version_num')::int >= 140000 AND t.tgconstraint = 0 \
                       THEN regexp_replace(pg_get_triggerdef(t.oid, true), '^CREATE TRIGGER', 'CREATE OR REPLACE TRIGGER') \
                       ELSE format(E'DROP TRIGGER IF EXISTS %I ON %s;\\n', t.tgname, t.tgrelid::regclass) || pg_get_triggerdef(t.oid, true) \
                     END || ';', \
                     CASE WHEN fn.nspname NOT IN ('pg_catalog', 'information_schema') THEN pg_get_functiondef(t.tgfoid) END, \
                     (SELECT count(*) FROM pg_trigger t2 WHERE t2.tgfoid = t.tgfoid)::text, \
                     format('%I.%I', fn.nspname, p.proname) \
                     FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
                     JOIN pg_proc p ON p.oid = t.tgfoid JOIN pg_namespace fn ON fn.oid = p.pronamespace \
                     WHERE c.relnamespace = {ns} AND t.tgname = {}{} LIMIT 1",
                    lit(&obj.name),
                    obj.table.as_deref().map(|t| format!(" AND c.relname = {}", lit(t))).unwrap_or_default()
                );
                let rows = self.meta_query(&sql).await?;
                let Some(r) = rows.first() else { return Ok(None) };
                let get = |i: usize| r.get(i).cloned().flatten();
                let Some(trigger) = get(0) else { return Ok(None) };
                let Some(function) = get(1) else { return Ok(Some(trigger)) };
                let shared = get(2).and_then(|n| n.parse::<u64>().ok()).unwrap_or(1);
                let note = if shared > 1 {
                    format!(
                        "-- The function the trigger runs, {}, shared with {} other trigger{}.",
                        get(3).unwrap_or_default(),
                        shared - 1,
                        if shared == 2 { "" } else { "s" }
                    )
                } else {
                    "-- The function the trigger runs.".to_string()
                };
                return Ok(Some(format!("{note}\n{};\n\n-- The trigger.\n{trigger}", function.trim_end())));
            }
            Some(ObjectKind::Index) => format!(
                "SELECT pg_get_indexdef(c.oid) || ';' FROM pg_class c WHERE c.relnamespace = {ns} AND c.relname = {}",
                lit(&obj.name)
            ),
            Some(ObjectKind::Sequence) if self.flavor == Flavor::Cockroach => {
                let name = Dialect::Postgres.qualified(&TableRef::new(Some(&schema), obj.name.clone()));
                return Ok(Some(self.show_create(&name).await?));
            }
            Some(ObjectKind::Sequence) => format!(
                "SELECT format('CREATE SEQUENCE %s.%s AS %s INCREMENT %s MINVALUE %s MAXVALUE %s START %s CACHE %s%s;', \
                 quote_ident(schemaname), quote_ident(sequencename), data_type, increment_by, min_value, max_value, start_value, cache_size, \
                 CASE WHEN cycle THEN ' CYCLE' ELSE '' END) || coalesce(E'\\n-- last value: ' || last_value, '') \
                 FROM pg_sequences WHERE schemaname = {} AND sequencename = {}",
                lit(&schema),
                lit(&obj.name)
            ),
            Some(ObjectKind::Type) => format!(
                "SELECT CASE t.typtype \
                   WHEN 'e' THEN format('CREATE TYPE %s AS ENUM (%s);', t.oid::regtype, (SELECT string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder) FROM pg_enum WHERE enumtypid = t.oid)) \
                   WHEN 'd' THEN format('CREATE DOMAIN %s AS %s%s;', t.oid::regtype, format_type(t.typbasetype, t.typtypmod), \
                     coalesce(' ' || (SELECT string_agg(pg_get_constraintdef(c.oid), ' ') FROM pg_constraint c WHERE c.contypid = t.oid), '')) \
                   WHEN 'c' THEN format('CREATE TYPE %s AS (%s);', t.oid::regtype, (SELECT string_agg(quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod), ', ' ORDER BY a.attnum) \
                     FROM pg_attribute a WHERE a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped)) \
                   ELSE format('-- %s type %s', t.typtype, t.oid::regtype) END \
                 FROM pg_type t WHERE t.typnamespace = {ns} AND t.typname = {}",
                lit(&obj.name)
            ),
            Some(ObjectKind::View)
            | Some(ObjectKind::MaterializedView)
            | Some(ObjectKind::Table)
            | Some(ObjectKind::ForeignTable) => {
                let d = self.details(&TableRef::new(Some(&schema), obj.name.clone())).await?;
                return Ok(d.ddl);
            }
            _ => return Ok(None),
        };
        let rows = self.meta_query(&sql).await?;
        Ok(rows.first().and_then(|r| r.first().cloned().flatten()))
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        self.run_statement(sql, ctx, false, true).await
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        let sql = Dialect::Postgres.count_sql(table, filter);
        if self.in_tx.load(Ordering::Acquire) {
            // Inside the user's transaction: count what they see.
            let rows = query_values(self, &sql).await?;
            return Ok(rows.first().and_then(|r| r.first()).and_then(value_i64).map(|n| n as u64));
        }
        let mut guard = self.meta.lock().await;
        if let Some(c) = guard.as_mut()
            && !c.healthy().await
        {
            *guard = None;
        }
        if guard.is_none() {
            *guard = Some(PgConn::connect(&self.opts).await?);
        }
        let conn = guard.as_mut().unwrap();
        conn.command("BEGIN READ ONLY").await?;
        let _ = conn.command("SET LOCAL statement_timeout = '30s'").await;
        let res = conn.simple(&sql).await;
        let _ = conn.command("ROLLBACK").await;
        let rows = res?;
        Ok(rows.first().and_then(|r| r.first().cloned().flatten()).and_then(|s| s.parse().ok()))
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.info.read_only {
            bail!("This connection is read only");
        }
        let mut conn = self.lock_main(None).await?;
        let nested = conn.tx_status != b'I';
        conn.command(if nested { "SAVEPOINT sag_apply" } else { "BEGIN" }).await?;
        let mut applied = 0u64;
        let mut failure: Option<anyhow::Error> = None;
        for (i, c) in changes.iter().enumerate() {
            let sql = Dialect::Postgres.change_sql(c);
            match conn.command(&sql).await {
                Ok(tag) => {
                    let n = affected_rows(&tag).unwrap_or(0);
                    if n != 1 {
                        failure = Some(anyhow::anyhow!(
                            "Change {} of {} would affect {n} rows instead of one; nothing was applied.\n{sql}",
                            i + 1,
                            changes.len()
                        ));
                        break;
                    }
                    applied += 1;
                }
                Err(e) => {
                    failure = Some(e.context(format!(
                        "Change {} of {} failed; nothing was applied.\n{sql}",
                        i + 1,
                        changes.len()
                    )));
                    break;
                }
            }
        }
        let end = match (&failure, nested) {
            (None, false) => "COMMIT",
            (None, true) => "RELEASE SAVEPOINT sag_apply",
            (Some(_), false) => "ROLLBACK",
            (Some(_), true) => "ROLLBACK TO SAVEPOINT sag_apply; RELEASE SAVEPOINT sag_apply",
        };
        let end_res = conn.command(end).await;
        self.in_tx.store(conn.tx_status != b'I', Ordering::Release);
        if let Some(f) = failure {
            return Err(f);
        }
        end_res?;
        Ok(applied)
    }

    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancel_main();
    }

    async fn close(&self) {
        if let Ok(mut c) = self.main.try_lock() {
            c.terminate().await;
        }
        if let Some(c) = self.meta.lock().await.as_mut() {
            c.terminate().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert_eq!(affected_rows("INSERT 0 5"), Some(5));
        assert_eq!(affected_rows("UPDATE 1"), Some(1));
        assert_eq!(affected_rows("SELECT 10"), Some(10));
        assert_eq!(affected_rows("CREATE TABLE"), None);
    }

    #[test]
    fn timing() {
        assert_eq!(
            trigger_timing("CREATE TRIGGER t BEFORE INSERT OR UPDATE ON public.a FOR EACH ROW EXECUTE FUNCTION f()")
                .as_deref(),
            Some("BEFORE INSERT OR UPDATE")
        );
    }

    #[test]
    fn cockroach() {
        assert_eq!(
            cockroach_version("CockroachDB CCL v26.4.2 (aarch64-unknown-linux-gnu, built 2026/12/03, go1.26.10)"),
            "CockroachDB 26.4.2"
        );
        assert_eq!(cockroach_version("CockroachDB OSS v23.1.0"), "CockroachDB 23.1.0");
        assert_eq!(cockroach_version("something else"), "CockroachDB");
        assert!(Flavor::Cockroach.system_schema("crdb_internal") && !Flavor::Postgres.system_schema("crdb_internal"));
        assert!(Flavor::Postgres.system_schema("pg_catalog") && !Flavor::Cockroach.system_schema("public"));
        let e = |m: &str| DbError::new(m).with_code("42601");
        assert!(several_statements(&e("prepared statement had 2 statements, expected 1")));
        assert!(reads_only("select * from users"));
        assert!(reads_only("  (SELECT 1)"));
        assert!(reads_only("-- users\nWITH t AS (SELECT 1) SELECT * FROM t"));
        assert!(reads_only("/* a */ /* b */ select 1"));
        assert!(!reads_only("-- select\ndelete from t"));
        assert!(reads_only("show search_path"));
        assert!(reads_only("EXPLAIN SELECT 1"));
        assert!(!reads_only("EXPLAIN ANALYZE DELETE FROM t"));
        assert!(!reads_only("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"));
        assert!(!reads_only("SELECT * INTO copy FROM t"));
        assert!(!reads_only("SELECT nextval('s')"));
        assert!(!reads_only("SELECT * FROM t FOR UPDATE"));
        assert!(!reads_only("UPDATE t SET a = 1"));
        assert!(!reads_only("BEGIN"));
        assert!(!reads_only(""));
        assert!(several_statements(&e("cannot insert multiple commands into a prepared statement")));
        assert!(!several_statements(&e("syntax error at or near \"x\"")));
    }

    #[test]
    fn session_state_of_statements() {
        let s = |sql: &str| session_state(sql).into_iter().collect::<Vec<_>>().join("|");
        assert_eq!(s("SET search_path TO staging, public"), "search_path");
        assert_eq!(s("set schema 'staging'"), "search_path");
        assert_eq!(s("SET SESSION search_path = staging"), "search_path");
        assert_eq!(s("SET ROLE reader"), "role");
        assert_eq!(s("SET SESSION AUTHORIZATION bob"), "session user");
        assert_eq!(s("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"), "transaction defaults");
        assert_eq!(s("SET TIME ZONE 'UTC'"), "time zone");
        assert_eq!(s("set timezone = 'UTC'"), "time zone");
        assert_eq!(s("SET datestyle = 'SQL, DMY'"), "datestyle");
        assert_eq!(s("SET myapp.tenant = '7'"), "myapp.tenant");
        assert_eq!(s("-- go\n/* now */ SET bytea_output = 'escape'"), "bytea_output");
        assert_eq!(s("CREATE TEMP TABLE t (n int)"), "temporary tables");
        assert_eq!(s("create local temporary table t as select 1"), "temporary tables");
        assert_eq!(s("CREATE OR REPLACE TEMP VIEW v AS SELECT 1"), "temporary tables");
        assert_eq!(s("SELECT * INTO TEMP t FROM users"), "temporary tables");
        assert_eq!(s("SELECT pg_catalog.set_config('search_path', 'x', false)"), "settings made with set_config");
        assert_eq!(s("SELECT pg_advisory_lock(1)"), "advisory locks");
        assert_eq!(s("USE movr"), "database");
        assert_eq!(s("SET search_path = a; CREATE TEMP TABLE t (n int)"), "search_path|temporary tables");
        // Nothing the next statements depend on.
        for sql in [
            "SELECT * FROM users",
            "UPDATE users SET search_path = 1",
            "INSERT INTO t SELECT 1 ON CONFLICT (id) DO UPDATE SET role = 'x'",
            "ALTER TABLE t SET SCHEMA archive",
            "SET LOCAL search_path = x",
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SET CONSTRAINTS ALL DEFERRED",
            "SET CLUSTER SETTING sql.defaults.distsql = 'off'",
            "SELECT pg_advisory_xact_lock(1)",
            "CREATE TABLE temps (n int)",
            "RESET search_path",
            "PREPARE q AS SELECT 1",
            // Only how fast, how long or what is logged.
            "SET application_name = 'x'",
            "SET statement_timeout = '5s'",
            "SET SESSION work_mem = '1GB'",
            "SET enable_seqscan = off",
            "SET max_parallel_workers_per_gather = 0",
            "",
        ] {
            assert_eq!(s(sql), "", "{sql}");
        }
        assert!(discards_all(" discard ALL") && !discards_all("DISCARD TEMP"));
    }

    #[test]
    fn lost_messages() {
        let set = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(lost_message(false, &set(&[]), false), None);
        assert_eq!(lost_message(false, &set(&[]), true), None);
        let m = lost_message(false, &set(&["search_path", "role", "temporary tables"]), false).unwrap();
        assert!(m.contains("the session's role, search_path and temporary tables with it"), "{m}");
        assert!(m.contains("did not run the statement"), "{m}");
        let m = lost_message(true, &set(&[]), false).unwrap();
        assert!(m.contains("open transaction") && m.contains("connected again"), "{m}");
        let m = lost_message(true, &set(&["search_path"]), true).unwrap();
        assert!(m.contains("open transaction") && m.contains("set up search_path again"), "{m}");
        assert!(m.contains("The next statement reconnects"), "{m}");
    }

    #[test]
    fn caret() {
        let detail = |shown: &str| format!("source SQL:\n{shown}");
        // One line; the caret counts bytes, the position counts characters (1-based).
        let sql = "select 'héllo', 2 frm x";
        assert_eq!(caret_position(sql, &detail("select 'héllo', 2 frm x\n                       ^")), Some(23));
        // The failing line is the last one shown.
        let sql = "select 1,\n  2 frm x\n  where true";
        assert_eq!(caret_position(sql, &detail("select 1,\n  2 frm x\n        ^")), Some(19));
        // At the very start.
        assert_eq!(caret_position("selec 1", &detail("selec 1\n^")), Some(1));
        // Anything else is left alone.
        assert_eq!(caret_position("select 1", "some other detail"), None);
        assert_eq!(caret_position("select 2", &detail("select 1\n^")), None);
        assert_eq!(caret_position("select 1", &detail("select 1\n  x^")), None);
    }
}
