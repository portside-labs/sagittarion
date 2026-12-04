//! MySQL and MariaDB.
//!
//! User statements run on one connection over the text protocol and stream into the result storage as
//! rows arrive. Metadata (and `KILL QUERY`) use a small pool of separate connections, so the sidebar never
//! waits for a long query and a query can always be stopped.

mod error;
mod meta;
mod tls;
mod types;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use mysql_async::consts::StatusFlags;
use mysql_async::prelude::Queryable;
use mysql_async::{
    Conn, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, QueryResult, SslOpts, TextProtocol, Value,
};
use parking_lot::Mutex;
use sag_core::CancellationToken;
use sag_core::{
    Capabilities, Catalog, Change, ConnectionConfig, DbError, DbKind, Dialect, Driver, ExecContext, ListRequest,
    NetTarget, ObjectRef, ObjectSummary, RowWriter, ServerInfo, SslMode, TableDetails, TableRef,
};

pub use error::syntax_error_position;
use types::Plan;

/// How long to keep reading the rest of a result after the row limit before asking the server to stop.
const DRAIN_GRACE: Duration = Duration::from_millis(100);
/// Ping the session before using it again after this long idle (the server may have dropped it).
const IDLE_CHECK: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// Connects to MySQL or MariaDB at `target` (see [`sag_core::NetTarget`]).
pub async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    // mysql_async builds rustls configs with the process default provider; make sure there is one.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ssl = tls::ssl_opts(&config.tls, &target.tls_host)?;
    let mut params = Params {
        host: target.host.trim().trim_start_matches('[').trim_end_matches(']').to_string(),
        port: target.port,
        user: config.user.clone(),
        password: config.secrets.password.clone(),
        ssl: ssl.clone(),
        read_only: config.read_only,
    };
    let database = Some(config.database.trim().to_string()).filter(|d| !d.is_empty());
    let mut first = open(params.main_opts(database.as_deref())).await;
    if let Err(e) = &first
        && tls::chain_only(&config.tls)
        && tls::name_mismatch(e)
        && let Some(o) = params.ssl.take()
    {
        // The chain verified; only the name did not match, which this mode allows.
        params.ssl = Some(tls::skip_name(o));
        first = open(params.main_opts(database.as_deref())).await;
    }
    let mut conn = match first {
        Ok(c) => c,
        Err(e) if config.tls.mode == SslMode::Prefer && tls::tls_failed(&e) => {
            // Prefer: the server does not offer TLS (or the handshake failed); connect in plain text.
            params.ssl = None;
            open(params.main_opts(database.as_deref())).await.map_err(|e| error::convert(e, None))?
        }
        Err(e) => {
            return Err(error::convert(e, None).context(format!("cannot connect to {}:{}", target.host, target.port)));
        }
    };
    let tls_on = params.ssl.is_some();
    let probe = "SELECT VERSION(), @@version_comment, CURRENT_USER(), DATABASE(), @@character_set_server; \
                 SHOW SESSION STATUS WHERE Variable_name IN ('Ssl_version', 'Ssl_cipher')";
    let sets = meta::text_sets(&mut conn, probe).await.0;
    let row = sets.first().and_then(|s| s.rows.first()).cloned().unwrap_or_default();
    let get = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
    let version = get(0);
    let mariadb = version.to_ascii_lowercase().contains("mariadb") || get(1).to_ascii_lowercase().contains("mariadb");
    let short = version.split('-').next().unwrap_or(&version).to_string();
    let mut tls_desc = String::from("off");
    if let Some(status) = sets.get(1) {
        let val = |name: &str| {
            status
                .rows
                .iter()
                .find(|r| r.first().cloned().flatten().as_deref() == Some(name))
                .and_then(|r| r.get(1).cloned().flatten())
                .filter(|v| !v.is_empty())
        };
        if let Some(v) = val("Ssl_version") {
            tls_desc = match val("Ssl_cipher") {
                Some(c) => format!("{v} ({c})"),
                None => v,
            };
        }
    }
    let current_db = Some(get(3)).filter(|d| !d.is_empty());
    let info = ServerInfo {
        version: format!("{} {short}", if mariadb { "MariaDB" } else { "MySQL" }),
        label: config.target(),
        details: vec![
            ("Server version".into(), version.clone()),
            ("Distribution".into(), get(1)),
            ("User".into(), get(2)),
            ("Connection id".into(), conn.id().to_string()),
            ("TLS".into(), if tls_on { tls_desc } else { "off".into() }),
            ("Server character set".into(), get(4)),
        ],
        read_only: config.read_only,
        database: current_db.clone(),
    };
    let pool = Pool::new(params.meta_opts());
    let in_tx = in_transaction(&conn);
    Ok(Arc::new(MySqlDriver {
        kind: config.kind,
        mariadb,
        params,
        main: tokio::sync::Mutex::new(Some(conn)),
        last_used: Mutex::new(SystemTime::now()),
        pool,
        running: AtomicU32::new(0),
        in_tx: AtomicBool::new(in_tx),
        current_db: Mutex::new(current_db),
        info: Mutex::new(info),
        runtime: tokio::runtime::Handle::current(),
    }))
}

async fn open(opts: Opts) -> Result<Conn, mysql_async::Error> {
    match tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(opts)).await {
        Ok(r) => r,
        Err(_) => Err(mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out connecting to the server",
        )))),
    }
}

fn in_transaction(conn: &Conn) -> bool {
    conn.last_ok_packet().is_some_and(|ok| ok.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS))
}

/// What is needed to (re)open connections.
#[derive(Clone)]
struct Params {
    host: String,
    port: u16,
    user: String,
    password: Option<String>,
    ssl: Option<SslOpts>,
    read_only: bool,
}

impl Params {
    fn base(&self) -> OptsBuilder {
        OptsBuilder::default()
            .ip_or_hostname(self.host.clone())
            .tcp_port(self.port)
            .user(Some(self.user.clone()).filter(|u| !u.is_empty()))
            .pass(self.password.clone())
            .ssl_opts(self.ssl.clone())
            // Never switch to a Unix socket behind the caller's back (the target may be a tunnel).
            .prefer_socket(false)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .tcp_nodelay(true)
            .connect_attribute("program_name", "Sagittarion")
    }

    /// The session user statements run on.
    fn main_opts(&self, database: Option<&str>) -> Opts {
        let mut init = Vec::new();
        if self.read_only {
            init.push("SET SESSION TRANSACTION READ ONLY".to_string());
        }
        self.base()
            .db_name(database.map(str::to_string))
            // UPDATE reports rows matched, not rows changed: saving edits checks that each change found its row.
            .client_found_rows(true)
            .stmt_cache_size(0)
            .init(init)
            .into()
    }

    /// Metadata and `KILL QUERY` connections.
    fn meta_opts(&self) -> Opts {
        let pool = PoolOpts::default()
            .with_constraints(PoolConstraints::new(0, 4).expect("valid constraints"))
            .with_reset_connection(false)
            .with_inactive_connection_ttl(Duration::from_secs(60))
            .with_ttl_check_interval(Duration::from_secs(30));
        self.base().pool_opts(pool).stmt_cache_size(0).into()
    }
}

pub struct MySqlDriver {
    kind: DbKind,
    mariadb: bool,
    params: Params,
    /// The user's session. `None` after it broke; reopened on next use.
    main: tokio::sync::Mutex<Option<Conn>>,
    /// When the session was last used. Wall-clock time, so that time asleep counts toward the idle check.
    last_used: Mutex<SystemTime>,
    pool: Pool,
    /// Connection id of the session while a statement runs, else 0.
    running: AtomicU32,
    in_tx: AtomicBool,
    current_db: Mutex<Option<String>>,
    info: Mutex<ServerInfo>,
    runtime: tokio::runtime::Handle,
}

/// Asks the server to stop whatever connection `id` is running. Needs no privilege for one's own sessions.
async fn kill_query(pool: Pool, id: u32) {
    let fut = async move {
        // A pooled connection the server dropped while idle fails once; a fresh one is opened.
        for _ in 0..2 {
            let Ok(mut c) = pool.get_conn().await else { continue };
            match c.query_drop(format!("KILL QUERY {id}")).await {
                Err(e) if !matches!(e, mysql_async::Error::Server(_)) => continue,
                Err(e) => tracing::debug!("KILL QUERY {id}: {e}"),
                Ok(()) => {}
            }
            return;
        }
    };
    let _ = tokio::time::timeout(KILL_TIMEOUT, fut).await;
}

impl MySqlDriver {
    /// Makes sure the session is usable, reconnecting (and saying so) if it was lost.
    async fn ensure_conn(&self, slot: &mut Option<Conn>, ctx: Option<&ExecContext>) -> anyhow::Result<()> {
        // A statement whose future was dropped mid-stream (the app gave up waiting after a cancel) leaves its
        // result on the wire: stop it and read past it, keeping the session (and its transaction).
        let abandoned = self.running.swap(0, Ordering::AcqRel);
        if abandoned != 0
            && let Some(c) = slot.as_mut()
        {
            kill_query(self.pool.clone(), abandoned).await;
            for _ in 0..2 {
                if c.query_drop("DO 0").await.is_ok() || c.is_disconnected() {
                    break;
                }
            }
        }
        let idle = self.last_used.lock().elapsed().unwrap_or_default();
        let healthy = match slot.as_mut() {
            Some(c) if c.is_disconnected() => false,
            Some(c) if idle > IDLE_CHECK => c.ping().await.is_ok(),
            Some(_) => true,
            None => false,
        };
        if healthy {
            return Ok(());
        }
        let was_open = slot.is_some();
        *slot = None;
        let db = self.current_db.lock().clone();
        let conn = open(self.params.main_opts(db.as_deref())).await.map_err(|e| error::convert(e, None))?;
        self.in_tx.store(false, Ordering::Release);
        if was_open && let Some(ctx) = ctx {
            ctx.notice(
                "The connection to the server was lost and has been re-opened; session state (variables, temporary \
                 tables, an open transaction) was reset.",
            );
        }
        *slot = Some(conn);
        Ok(())
    }

    /// Runs one statement on the session and streams its results.
    async fn stream(&self, conn: &mut Conn, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let t0 = Instant::now();
        let conn_id = conn.id();
        let mut warnings = 0u16;
        let is_call = first_keyword(sql) == "CALL";
        {
            let mut result = conn.query_iter(sql).await.map_err(|e| self.error(e, sql, ctx))?;
            let mut produced_rows = false;
            loop {
                let columns = result.columns().filter(|c| !c.is_empty());
                match columns {
                    Some(columns) => {
                        produced_rows = true;
                        let (metas, plans): (Vec<_>, Vec<_>) = columns.iter().map(types::column_meta).unzip();
                        let mut w = ctx.rows(metas);
                        let mut stopped = w.is_full();
                        while !stopped {
                            match result.next().await {
                                Ok(Some(row)) => {
                                    write_row(|i| row.as_ref(i), &plans, &mut w);
                                    if !w.end_row() {
                                        stopped = true;
                                    }
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    w.finish(false);
                                    if ctx.is_cancelled() {
                                        // Stopped by KILL QUERY: keep the rows read so far.
                                        return Ok(());
                                    }
                                    return Err(self.error(e, sql, ctx));
                                }
                            }
                        }
                        if stopped {
                            let more = self.drain(&mut result, conn_id, ctx).await;
                            w.finish(more);
                            if ctx.is_cancelled() {
                                let _ = result.drop_result().await;
                                return Ok(());
                            }
                        } else {
                            w.finish(false);
                        }
                        warnings = warnings.max(result.warnings());
                    }
                    None => {
                        let affected = result.affected_rows();
                        let info = result.info().into_owned();
                        let last_id = result.last_insert_id().filter(|id| *id > 0);
                        warnings = warnings.max(result.warnings());
                        // A CALL ends with an OK packet after its result sets; it says nothing new.
                        if !(is_call && produced_rows && affected == 0 && info.is_empty()) {
                            let mut message = info.trim().to_string();
                            if let Some(id) = last_id {
                                if !message.is_empty() {
                                    message.push_str("; ");
                                }
                                message.push_str(&format!("last insert id {id}"));
                            }
                            ctx.done(Some(affected), Some(message).filter(|m| !m.is_empty()), t0.elapsed());
                        }
                        if let Err(e) = result.next().await {
                            return Err(self.error(e, sql, ctx));
                        }
                    }
                }
                if result.is_empty() {
                    // mysql_async reports a later statement's failure on the read after the last result.
                    if let Err(e) = result.next().await {
                        return Err(self.error(e, sql, ctx));
                    }
                    break;
                }
            }
        }
        if warnings > 0 {
            self.report_warnings(conn, ctx).await;
        }
        Ok(())
    }

    /// Reads and discards the rest of the current result set after the row limit (the protocol has no
    /// other way to end it). A result still streaming after [`DRAIN_GRACE`] is stopped with `KILL QUERY`.
    /// Returns whether any rows were left.
    async fn drain(
        &self,
        result: &mut QueryResult<'_, 'static, TextProtocol>,
        conn_id: u32,
        ctx: &ExecContext,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + DRAIN_GRACE;
        let mut more = false;
        let mut kill: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            let next = result.next();
            tokio::pin!(next);
            let r = loop {
                tokio::select! {
                    r = &mut next => break r,
                    _ = tokio::time::sleep_until(deadline), if kill.is_none() && !ctx.is_cancelled() => {
                        // Cancellation has its own watcher; this is for the row limit.
                        kill = Some(tokio::spawn(kill_query(self.pool.clone(), conn_id)));
                    }
                }
            };
            match r {
                Ok(Some(_)) => more = true,
                Ok(None) => break,
                Err(_) => {
                    // Interrupted by KILL QUERY (or another error): the set is over.
                    more = true;
                    break;
                }
            }
        }
        if let Some(k) = kill {
            // Never let a late KILL reach the next statement on this session.
            let _ = tokio::time::timeout(KILL_TIMEOUT, k).await;
        }
        more
    }

    async fn report_warnings(&self, conn: &mut Conn, ctx: &ExecContext) {
        let (sets, _) = meta::text_sets(conn, "SHOW WARNINGS LIMIT 20").await;
        if let Some(set) = sets.first() {
            for r in &set.rows {
                let level = r.first().cloned().flatten().unwrap_or_default();
                let code = r.get(1).cloned().flatten().unwrap_or_default();
                let msg = r.get(2).cloned().flatten().unwrap_or_default();
                ctx.notice(format!("{level} {code}: {msg}"));
            }
        }
    }

    fn error(&self, e: mysql_async::Error, sql: &str, ctx: &ExecContext) -> anyhow::Error {
        if ctx.is_cancelled() && error::server_code(&e) == Some(1317) {
            return DbError::new("Cancelled").into();
        }
        if error::server_code(&e) == Some(1213) {
            // A deadlock rolls the transaction back.
            self.in_tx.store(false, Ordering::Release);
        }
        error::convert(e, Some(sql))
    }

    /// After `USE`, reads the session's database.
    async fn refresh_database(&self, conn: &mut Conn) {
        let (sets, _) = meta::text_sets(conn, "SELECT DATABASE()").await;
        let db = sets.first().and_then(|s| s.rows.first()).and_then(|r| r.first().cloned().flatten());
        *self.current_db.lock() = db.clone();
        self.info.lock().database = db;
    }

    pub(crate) fn current_database(&self) -> Option<String> {
        self.current_db.lock().clone()
    }

    pub(crate) fn is_mariadb(&self) -> bool {
        self.mariadb
    }

    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    async fn apply_on(&self, conn: &mut Conn, changes: &[Change]) -> anyhow::Result<u64> {
        let in_tx = in_transaction(conn) || self.in_tx.load(Ordering::Acquire);
        // Inside the user's transaction a savepoint keeps the batch atomic without committing their work.
        let (begin, commit, rollback) = if in_tx {
            ("SAVEPOINT sag_apply", "RELEASE SAVEPOINT sag_apply", "ROLLBACK TO SAVEPOINT sag_apply")
        } else {
            ("START TRANSACTION", "COMMIT", "ROLLBACK")
        };
        // Literals escape backslashes; make sure the session reads them that way.
        let mut restore_mode: Option<String> = None;
        if changes_need_backslash_escapes(changes) {
            let (sets, _) = meta::text_sets(conn, "SELECT @@SESSION.sql_mode").await;
            let mode = sets.first().and_then(|s| s.rows.first()).and_then(|r| r.first().cloned().flatten());
            if let Some(mode) = mode.filter(|m| m.to_ascii_uppercase().contains("NO_BACKSLASH_ESCAPES")) {
                conn.query_drop("SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')")
                    .await
                    .map_err(|e| error::convert(e, None))?;
                restore_mode = Some(mode);
            }
        }
        let res = async {
            conn.query_drop(begin).await.map_err(|e| error::convert(e, Some(begin)))?;
            for (i, change) in changes.iter().enumerate() {
                let sql = Dialect::MySql.change_sql(change);
                if let Err(e) = conn.query_drop(sql.as_str()).await {
                    let _ = conn.query_drop(rollback).await;
                    return Err(error::convert(e, Some(&sql)).context(format!(
                        "change {} of {}: {sql}",
                        i + 1,
                        changes.len()
                    )));
                }
                if matches!(change, Change::Update { .. } | Change::Delete { .. }) {
                    let mut n = conn.affected_rows();
                    if n == 0 {
                        // Rows matched but unchanged still count as found.
                        n = matched_rows(&conn.info()).unwrap_or(0);
                    }
                    if n != 1 {
                        let _ = conn.query_drop(rollback).await;
                        bail!(
                            "change {} of {} would affect {n} rows instead of exactly 1; nothing was saved: {sql}",
                            i + 1,
                            changes.len()
                        );
                    }
                }
            }
            conn.query_drop(commit).await.map_err(|e| error::convert(e, Some(commit)))?;
            Ok(changes.len() as u64)
        }
        .await;
        if let Some(mode) = restore_mode {
            let _ = conn.query_drop(format!("SET SESSION sql_mode = {}", meta::lit(&mode))).await;
        }
        res
    }
}

/// Whether some text in `changes` contains characters MySQL literals escape with a backslash.
fn changes_need_backslash_escapes(changes: &[Change]) -> bool {
    let text = |v: &sag_core::Value| matches!(v, sag_core::Value::Text(s) if s.contains(['\\', '\0']));
    changes.iter().any(|c| match c {
        Change::Update { key, values, .. } => key.iter().chain(values).any(|(_, v)| text(v)),
        Change::Insert { values, .. } => values.iter().any(|(_, v)| text(v)),
        Change::Delete { key, .. } => key.iter().any(|(_, v)| text(v)),
    })
}

/// `Rows matched: 1  Changed: 0  Warnings: 0` → 1.
fn matched_rows(info: &str) -> Option<u64> {
    let rest = &info[info.find("Rows matched:")? + "Rows matched:".len()..];
    let rest = rest.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Writes one text-protocol row; `cell(i)` reads column `i`.
#[inline]
fn write_row<'a>(cell: impl Fn(usize) -> Option<&'a Value>, plans: &[Plan], w: &mut RowWriter) {
    for (i, plan) in plans.iter().enumerate() {
        let col = w.col(i);
        match cell(i) {
            None | Some(Value::NULL) => col.push_null(),
            Some(Value::Bytes(b)) => match plan {
                Plan::Int => match types::parse_i64(b) {
                    Some(v) => col.push_i64(v),
                    None => col.push_text_bytes(b),
                },
                Plan::UInt => match types::parse_u64(b) {
                    Some(v) => col.push_u64(v),
                    None => col.push_text_bytes(b),
                },
                Plan::Float => match std::str::from_utf8(b).ok().and_then(|s| s.parse::<f64>().ok()) {
                    Some(v) => col.push_f64(v),
                    None => col.push_text_bytes(b),
                },
                Plan::Bool => col.push_bool(b.iter().any(|x| *x != 0)),
                Plan::Bit => match types::bits_to_u64(b) {
                    Some(v) => col.push_u64(v),
                    None => col.push_bytes(b),
                },
                Plan::Text => col.push_text_bytes(b),
                Plan::Bytes => col.push_bytes(b),
            },
            // The text protocol only sends bytes; anything else is converted generically.
            Some(other) => col.push_value(value_to_owned(other)),
        }
    }
}

fn value_to_owned(v: &Value) -> sag_core::Value {
    match v {
        Value::NULL => sag_core::Value::Null,
        Value::Bytes(b) => sag_core::Value::Text(String::from_utf8_lossy(b).into_owned()),
        Value::Int(i) => sag_core::Value::Int(*i),
        Value::UInt(u) => sag_core::Value::UInt(*u),
        Value::Float(f) => sag_core::Value::Float(*f as f64),
        Value::Double(f) => sag_core::Value::Float(*f),
        other => sag_core::Value::Text(other.as_sql(true).trim_matches('\'').to_string()),
    }
}

/// The first keyword of a statement, skipping comments and whitespace.
fn first_keyword(sql: &str) -> String {
    let mut s = sql.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or("").trim_start();
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.find("*/").map(|i| &rest[i + 2..]).unwrap_or("").trim_start();
        } else if let Some(rest) = s.strip_prefix('#') {
            s = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or("").trim_start();
        } else {
            break;
        }
    }
    s.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_uppercase()
}

/// Issues `KILL QUERY` for the session when the run is cancelled.
struct CancelWatcher {
    token: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl CancelWatcher {
    fn new(token: CancellationToken, pool: Pool, conn_id: u32) -> Self {
        let t = token.clone();
        let task = tokio::spawn(async move {
            t.cancelled().await;
            kill_query(pool, conn_id).await;
        });
        CancelWatcher { token, task }
    }

    /// Waits for a KILL that was triggered (so it cannot hit a later statement), else stops watching.
    async fn finish(self) {
        if self.token.is_cancelled() {
            let _ = tokio::time::timeout(KILL_TIMEOUT, self.task).await;
        } else {
            self.task.abort();
        }
    }
}

#[async_trait]
impl Driver for MySqlDriver {
    fn kind(&self) -> DbKind {
        self.kind
    }

    fn info(&self) -> ServerInfo {
        self.info.lock().clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::MySql,
            // Events are listed as `Other`.
            object_kinds: meta::object_kinds(self.mariadb),
            edit: true,
            transactions: true,
            explain: Some("EXPLAIN "),
            sql_filter: true,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        meta::catalog(self).await
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        meta::list_objects(self, req).await
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        meta::table_details(self, table).await
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        meta::definition(self, obj).await
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let mut guard = self.main.lock().await;
        self.ensure_conn(&mut guard, Some(ctx)).await?;
        let conn = guard.as_mut().ok_or_else(|| anyhow!("not connected"))?;
        let conn_id = conn.id();
        self.running.store(conn_id, Ordering::Release);
        let watcher = CancelWatcher::new(ctx.cancel_token().clone(), self.pool.clone(), conn_id);
        // Per-statement read-only, where the connection itself is not.
        let read_only = ctx.read_only && !self.params.read_only && !self.in_tx.load(Ordering::Acquire);
        let mut res = Ok(());
        if read_only {
            res = conn.query_drop("SET SESSION TRANSACTION READ ONLY").await.map_err(|e| error::convert(e, None));
        }
        if res.is_ok() {
            res = self.stream(conn, sql, ctx).await;
        }
        if read_only && !conn.is_disconnected() {
            let _ = conn.query_drop("SET SESSION TRANSACTION READ WRITE").await;
        }
        self.running.store(0, Ordering::Release);
        watcher.finish().await;
        if conn.is_disconnected() {
            *guard = None;
        } else {
            if let Some(ok) = conn.last_ok_packet() {
                self.in_tx.store(ok.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS), Ordering::Release);
            }
            if res.is_ok() && first_keyword(sql) == "USE" {
                self.refresh_database(conn).await;
            }
        }
        *self.last_used.lock() = SystemTime::now();
        res
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if changes.is_empty() {
            return Ok(0);
        }
        let mut guard = self.main.lock().await;
        self.ensure_conn(&mut guard, None).await?;
        let conn = guard.as_mut().ok_or_else(|| anyhow!("not connected"))?;
        let res = self.apply_on(conn, changes).await;
        if conn.is_disconnected() {
            *guard = None;
        } else if let Some(ok) = conn.last_ok_packet() {
            self.in_tx.store(ok.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS), Ordering::Release);
        }
        *self.last_used.lock() = SystemTime::now();
        res
    }

    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        let id = self.running.load(Ordering::Acquire);
        if id != 0 {
            self.runtime.spawn(kill_query(self.pool.clone(), id));
        }
    }

    async fn close(&self) {
        if let Some(conn) = self.main.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), conn.disconnect()).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), self.pool.clone().disconnect()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_matched_rows() {
        assert_eq!(matched_rows("Rows matched: 1  Changed: 0  Warnings: 0"), Some(1));
        assert_eq!(matched_rows("Records: 3  Duplicates: 0  Warnings: 0"), None);
    }

    #[test]
    fn finds_first_keyword() {
        assert_eq!(first_keyword("# c\n -- d\n/* e */ use `db`"), "USE");
        assert_eq!(first_keyword("select 1"), "SELECT");
    }

    #[test]
    fn detects_backslashes_in_changes() {
        let t = TableRef::bare("t");
        let plain = Change::Insert { table: t.clone(), values: vec![("a".into(), sag_core::Value::Text("x".into()))] };
        let slash = Change::Delete { table: t, key: vec![("a".into(), sag_core::Value::Text("a\\b".into()))] };
        assert!(!changes_need_backslash_escapes(std::slice::from_ref(&plain)));
        assert!(changes_need_backslash_escapes(&[plain, slash]));
    }

    #[test]
    fn writes_text_protocol_rows() {
        use sag_core::{Cell, ColumnMeta, Outcome, Run, ValueKind};
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run.clone(), "q");
        let metas = vec![
            ColumnMeta::new("i", "INT", ValueKind::Int),
            ColumnMeta::new("u", "BIGINT UNSIGNED", ValueKind::Int),
            ColumnMeta::new("f", "DOUBLE", ValueKind::Float),
            ColumnMeta::new("b", "BIT(1)", ValueKind::Bool),
            ColumnMeta::new("bits", "BIT(16)", ValueKind::Int),
            ColumnMeta::new("t", "VARCHAR", ValueKind::Text),
            ColumnMeta::new("bin", "VARBINARY", ValueKind::Binary),
            ColumnMeta::new("d", "DECIMAL", ValueKind::Decimal),
        ];
        let plans = [Plan::Int, Plan::UInt, Plan::Float, Plan::Bool, Plan::Bit, Plan::Text, Plan::Bytes, Plan::Text];
        let row = [
            Value::Bytes(b"-42".to_vec()),
            Value::Bytes(b"18446744073709551615".to_vec()),
            Value::Bytes(b"2.5".to_vec()),
            Value::Bytes(vec![1]),
            Value::Bytes(vec![1, 0]),
            Value::Bytes("héllo".as_bytes().to_vec()),
            Value::Bytes(vec![0, 255]),
            Value::NULL,
        ];
        let mut w = ctx.rows(metas);
        write_row(|i| row.get(i), &plans, &mut w);
        w.end_row();
        w.finish(false);
        let Outcome::Rows(rs) = run.outcomes().remove(0) else { panic!() };
        let s = rs.snapshot();
        assert_eq!(s.cell(0, 0), Cell::Int(-42));
        assert_eq!(s.cell(0, 1), Cell::UInt(u64::MAX));
        assert_eq!(s.cell(0, 2), Cell::Float(2.5));
        assert_eq!(s.cell(0, 3), Cell::Bool(true));
        assert_eq!(s.cell(0, 4), Cell::UInt(256));
        assert_eq!(s.cell(0, 5), Cell::Text("héllo"));
        assert_eq!(s.cell(0, 6), Cell::Bytes(&[0, 255]));
        assert_eq!(s.cell(0, 7), Cell::Null);
    }
}
