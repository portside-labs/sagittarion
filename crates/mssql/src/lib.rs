//! Microsoft SQL Server and Azure SQL over TDS ([`tiberius`], rustls).
//!
//! * Two connections: one runs the user's statements, the other answers the sidebar (it follows the
//!   database the first is in), so metadata never waits behind a long query.
//! * Each statement is sent as a SQL batch and its result sets are streamed straight into the grid. When the
//!   run is cancelled, or the row limit is reached on a read-only statement in a session without state worth
//!   keeping, the driver sends a TDS attention (the server stops and acknowledges). When the acknowledgement
//!   cannot be read (tiberius 0.13 stops reading at the end of the cancelled request's response, and SQL Server
//!   often sends the acknowledgement as a separate message), or does not come within a few seconds, the
//!   connection is dropped and the next statement re-opens it in the same database. The session's transaction,
//!   temporary tables and `SET` options are lost then, and the driver says so; so at the row limit a session
//!   holding such state reads and drops the remaining rows instead of stopping the server.
//! * After each statement one small query reads `@@ROWCOUNT` (the DML count: the driver library does not
//!   expose DONE tokens), `@@TRANCOUNT` (transaction state) and `DB_NAME()` (after `USE`).

mod conn;
mod convert;
mod meta;
mod sql;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use futures::TryStreamExt;
use sag_core::{
    CancellationToken, Capabilities, Catalog, Change, ConnectionConfig, DbError, DbKind, Dialect, Driver, ExecContext,
    ListRequest, NetTarget, ObjectKind, ObjectRef, ObjectSummary, ServerInfo, TableDetails, TableRef, Value,
};
use tiberius::QueryItem;

use conn::{Conn, Spec};

/// How long the server gets to acknowledge an attention before the connection is dropped.
const ATTENTION_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the statement connection may sit unused before it is pinged before use: one that died while the
/// computer slept, or that a NAT router forgot, looks alive until something is sent on it.
const IDLE_CHECK: Duration = Duration::from_secs(30);
const PING_TIMEOUT: Duration = Duration::from_secs(5);
/// The error when the connection was found gone inside a transaction: nothing meant for the transaction runs
/// outside it.
const TX_LOST: &str = "The connection to the server was lost, and the open transaction with it: the server rolled it \
                       back. Sagittarion connected again; run the transaction again from its start";

/// Connects to SQL Server: one connection for statements, one for metadata.
pub async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    let spec = conn::build_spec(config, target)?;
    let (main, meta) = tokio::join!(conn::open(&spec), conn::open(&spec));
    let mut main = main?;
    let sets = collect_sets(
        &mut main,
        "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)), CAST(SERVERPROPERTY('Edition') AS \
         nvarchar(128)), CAST(SERVERPROPERTY('EngineEdition') AS int), DB_NAME(), SUSER_SNAME(), @@SPID, \
         SCHEMA_NAME(), @@TRANCOUNT",
    )
    .await
    .map_err(|e| sql::map_error(e, ""))?;
    let row = sets.first().and_then(|s| s.first()).cloned().unwrap_or_default();
    let text = |i: usize| row.get(i).and_then(sag_core::value_string).unwrap_or_default();
    let product_version = text(0);
    let edition = text(1);
    let engine = row.get(2).and_then(|v| if let Value::Int(i) = v { Some(*i) } else { None }).unwrap_or(0);
    let database = text(3);
    let product = product_name(engine, &product_version);
    let mut label = target.tls_host.clone();
    let instance = config.option(sag_core::opt::INSTANCE).trim();
    if !instance.is_empty() {
        label = format!("{label}\\{instance}");
    }
    let mut details = vec![("Edition".to_string(), edition), ("Version".to_string(), product_version.clone())];
    details.push(("Login".to_string(), text(4)));
    details.push(("Session".to_string(), text(5)));
    details.push(("Encryption".to_string(), spec.tls_label.clone()));
    let info = ServerInfo {
        version: format!("{product} {product_version}"),
        label: format!("{database} on {label}"),
        details,
        read_only: config.read_only,
        database: Some(database.clone()),
    };
    let meta = match meta {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("SQL Server metadata connection failed, retrying on first use: {e:#}");
            None
        }
    };
    let mut meta_conn = MetaConn { conn: meta, db: Some(database.clone()) };
    if let Some(c) = meta_conn.conn.as_mut() {
        meta::prepare(c).await;
    }
    Ok(Arc::new(MssqlDriver {
        spec,
        main: tokio::sync::Mutex::new(Some(main)),
        meta: tokio::sync::Mutex::new(meta_conn),
        in_tx: AtomicBool::new(false),
        stateful: AtomicBool::new(false),
        db: parking_lot::Mutex::new(Some(database)),
        default_schema: parking_lot::Mutex::new(Some(text(6)).filter(|s| !s.is_empty())),
        running: parking_lot::Mutex::new(None),
        read_only: config.read_only,
        info: parking_lot::Mutex::new(info),
        last_used: parking_lot::Mutex::new(SystemTime::now()),
    }))
}

/// `SQL Server 2022`, `Azure SQL Database`… from `SERVERPROPERTY`.
fn product_name(engine_edition: i64, version: &str) -> String {
    match engine_edition {
        5 => return "Azure SQL Database".into(),
        8 => return "Azure SQL Managed Instance".into(),
        6 | 11 => return "Azure Synapse Analytics".into(),
        9 => return "Azure SQL Edge".into(),
        _ => {}
    }
    let major: u32 = version.split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
    let year = match major {
        17 => "2025",
        16 => "2022",
        15 => "2019",
        14 => "2017",
        13 => "2016",
        12 => "2014",
        11 => "2012",
        10 => "2008",
        _ => "",
    };
    if year.is_empty() { "SQL Server".into() } else { format!("SQL Server {year}") }
}

pub(crate) struct MetaConn {
    pub conn: Option<Conn>,
    /// The database the connection is in.
    pub db: Option<String>,
}

pub(crate) struct MssqlDriver {
    spec: Spec,
    /// `None` after a failure: re-opened by the next statement.
    main: tokio::sync::Mutex<Option<Conn>>,
    meta: tokio::sync::Mutex<MetaConn>,
    in_tx: AtomicBool,
    /// The session holds state that re-opening the connection would lose (temporary tables, `SET` options…).
    stateful: AtomicBool,
    /// The database the statement connection is in (follows `USE`).
    db: parking_lot::Mutex<Option<String>>,
    default_schema: parking_lot::Mutex<Option<String>>,
    running: parking_lot::Mutex<Option<CancellationToken>>,
    read_only: bool,
    info: parking_lot::Mutex<ServerInfo>,
    /// When the statement connection was last used. Wall-clock time, so that time asleep counts.
    last_used: parking_lot::Mutex<SystemTime>,
}

/// Every result set of a batch as owned values. For small queries.
pub(crate) async fn collect_sets(conn: &mut Conn, sql: &str) -> Result<Vec<Vec<Vec<Value>>>, tiberius::error::Error> {
    let mut stream = conn.simple_query(sql).await?;
    let mut sets: Vec<Vec<Vec<Value>>> = Vec::new();
    while let Some(item) = stream.try_next().await? {
        match item {
            QueryItem::Metadata(_) => sets.push(Vec::new()),
            QueryItem::Row(row) => {
                if sets.is_empty() {
                    sets.push(Vec::new());
                }
                if let Some(set) = sets.last_mut() {
                    set.push(row.cells().map(|(_, d)| convert::to_value(d)).collect());
                }
            }
        }
    }
    Ok(sets)
}

/// How streaming a statement ended.
enum End {
    /// Read to the end.
    Complete,
    /// Stopped at the row limit; the rest is to be abandoned with an attention.
    Abandon,
    /// Cancelled before anything was sent.
    CancelledEarly,
    /// Cancelled while the server was working: an attention is needed.
    Cancelled,
    Failed(tiberius::error::Error),
}

/// Resolves when the run or the statement is cancelled.
async fn cancelled(ctx: &ExecContext, own: &CancellationToken) {
    tokio::select! {
        _ = ctx.cancel_token().cancelled() => {}
        _ = own.cancelled() => {}
    }
}

fn cancelled_error() -> anyhow::Error {
    DbError::new("Cancelled").into()
}

/// Runs one batch, streaming every result set into `ctx`. Returns how it ended and whether it produced any
/// result set. `may_abandon`: past the row limit the server may be stopped (else the rest is read and dropped).
async fn stream_batch(
    conn: &mut Conn,
    sql: &str,
    ctx: &ExecContext,
    own: &CancellationToken,
    may_abandon: bool,
) -> (End, bool) {
    if ctx.is_cancelled() || own.is_cancelled() {
        return (End::CancelledEarly, false);
    }
    let cancel = cancelled(ctx, own);
    tokio::pin!(cancel);
    let mut stream = tokio::select! {
        biased;
        _ = &mut cancel => return (End::Cancelled, false),
        r = conn.simple_query(sql) => match r {
            Ok(s) => s,
            Err(e) => return (End::Failed(e), false),
        },
    };
    let mut writer: Option<(sag_core::RowWriter, Vec<convert::Mode>)> = None;
    let mut saw_result = false;
    // The current result reached the row limit; rows after it are dropped.
    let mut full = false;
    let mut dropped = false;
    loop {
        let item = tokio::select! {
            biased;
            _ = &mut cancel => {
                if let Some((w, _)) = writer.take() {
                    w.finish(false);
                }
                return (End::Cancelled, saw_result);
            }
            i = stream.try_next() => i,
        };
        match item {
            Ok(None) => {
                if let Some((w, _)) = writer.take() {
                    w.finish(dropped);
                }
                return (End::Complete, saw_result);
            }
            Err(e) => {
                if let Some((w, _)) = writer.take() {
                    w.finish(false);
                }
                return (End::Failed(e), saw_result);
            }
            Ok(Some(QueryItem::Metadata(m))) => {
                if let Some((w, _)) = writer.take() {
                    w.finish(dropped);
                }
                let (metas, modes) = convert::columns(m.columns());
                writer = Some((ctx.rows(metas), modes));
                saw_result = true;
                full = false;
                dropped = false;
            }
            Ok(Some(QueryItem::Row(row))) => {
                let Some((w, modes)) = writer.as_mut() else { continue };
                if full {
                    dropped = true;
                    if may_abandon {
                        // A plain read in a session without state: nothing is lost by stopping the server now.
                        if let Some((w, _)) = writer.take() {
                            w.finish(true);
                        }
                        return (End::Abandon, saw_result);
                    }
                    // A statement that writes (INSERT … OUTPUT, a procedure) runs to the end, and a session with a
                    // transaction or temporary tables is not risked on an attention: the extra rows are read and
                    // dropped.
                    continue;
                }
                for (i, (_, data)) in row.cells().enumerate() {
                    convert::push_cell(w.col(i), data, modes[i]);
                }
                if !w.end_row() {
                    if ctx.is_cancelled() || own.is_cancelled() {
                        if let Some((w, _)) = writer.take() {
                            w.finish(false);
                        }
                        return (End::Cancelled, saw_result);
                    }
                    full = true;
                }
            }
        }
    }
}

/// Session state read after each statement.
struct State {
    rowcount: Option<i64>,
    trancount: Option<i64>,
    db: Option<String>,
}

async fn read_state(conn: &mut Conn) -> Result<State, tiberius::error::Error> {
    let sets = collect_sets(conn, "SELECT CAST(@@ROWCOUNT AS bigint), @@TRANCOUNT, DB_NAME()").await?;
    // Under SET SHOWPLAN_* or NOEXEC the query returns something else (or nothing): ignore it then.
    let row = sets.into_iter().next().and_then(|s| s.into_iter().next()).filter(|r| r.len() == 3);
    let Some(row) = row else { return Ok(State { rowcount: None, trancount: None, db: None }) };
    let int = |v: &Value| if let Value::Int(i) = v { Some(*i) } else { None };
    Ok(State { rowcount: int(&row[0]), trancount: int(&row[1]), db: sag_core::value_string(&row[2]) })
}

impl MssqlDriver {
    /// Opens the statement connection if it was dropped, back in the database it was in. After a pause the
    /// connection is pinged first, and replaced when it does not answer.
    async fn ensure_main<'a>(
        &self,
        guard: &'a mut Option<Conn>,
        ctx: Option<&ExecContext>,
    ) -> anyhow::Result<&'a mut Conn> {
        let idle = SystemTime::now().duration_since(*self.last_used.lock()).unwrap_or_default();
        let mut lost_tx = false;
        if let Some(c) = guard.as_mut()
            && idle >= IDLE_CHECK
            && !matches!(tokio::time::timeout(PING_TIMEOUT, collect_sets(c, "SELECT 1")).await, Ok(Ok(_)))
        {
            tracing::debug!("the statement connection did not answer a ping after {idle:?}; re-opening it");
            *guard = None;
            lost_tx = self.in_tx.load(Ordering::Acquire);
        }
        if guard.is_none() {
            let c = self.reopen().await?;
            let lost = self.session_lost();
            *guard = Some(c);
            if lost_tx {
                anyhow::bail!(TX_LOST);
            }
            if let (Some(ctx), Some(lost)) = (ctx, lost) {
                ctx.notice(format!("The connection was re-opened; {lost}"));
            }
        }
        Ok(guard.as_mut().expect("connection"))
    }

    /// A new statement connection, in the database the old one was in.
    async fn reopen(&self) -> anyhow::Result<Conn> {
        let mut c = conn::open(&self.spec).await?;
        let db = self.db.lock().clone();
        if let Some(db) = db {
            let use_db = format!("USE {}", Dialect::TSql.quote_ident(&db));
            if let Err(e) = collect_sets(&mut c, &use_db).await {
                tracing::warn!("could not return to database {db}: {e}");
            }
        }
        *self.last_used.lock() = SystemTime::now();
        Ok(c)
    }

    /// Forgets the session state of a connection that is gone; says what was lost, if anything.
    fn session_lost(&self) -> Option<&'static str> {
        let tx = self.in_tx.swap(false, Ordering::AcqRel);
        let state = self.stateful.swap(false, Ordering::AcqRel);
        match (tx, state) {
            (true, _) => Some("the open transaction was rolled back by the server."),
            (false, true) => Some("the session's temporary tables and SET options were reset."),
            _ => None,
        }
    }

    /// Records the session state after a statement.
    fn apply_state(&self, st: &State) {
        if let Some(n) = st.trancount {
            self.in_tx.store(n > 0, Ordering::Release);
        }
        if let Some(db) = &st.db {
            let changed = self.db.lock().as_deref() != Some(db.as_str());
            if changed {
                *self.db.lock() = Some(db.clone());
                let mut info = self.info.lock();
                info.database = Some(db.clone());
                if let Some((_, host)) = info.label.split_once(" on ") {
                    info.label = format!("{db} on {host}");
                }
            }
        }
    }

    /// Stops the request in flight with an attention. On failure the connection is dropped.
    async fn attention(&self, guard: &mut Option<Conn>, ctx: &ExecContext) -> bool {
        let Some(c) = guard.as_mut() else { return false };
        match tokio::time::timeout(ATTENTION_TIMEOUT, c.cancel_query()).await {
            Ok(Ok(())) => true,
            res => {
                tracing::debug!("attention not acknowledged ({res:?}); dropping the connection");
                *guard = None;
                if let Some(lost) = self.session_lost() {
                    ctx.notice(format!("The connection was closed to stop the statement; {lost}"));
                }
                false
            }
        }
    }

    /// Runs a batch on the statement connection. With `retry`, a batch that only reads and failed because the
    /// connection was gone, before any result, is sent again on a new connection.
    async fn execute_inner(
        &self,
        sql: &str,
        ctx: &ExecContext,
        own: &CancellationToken,
        retry: bool,
    ) -> anyhow::Result<()> {
        let mut guard = tokio::select! {
            g = self.main.lock() => g,
            _ = cancelled(ctx, own) => return Err(cancelled_error()),
        };
        let t0 = Instant::now();
        let conn = tokio::select! {
            c = self.ensure_main(&mut guard, Some(ctx)) => c?,
            _ = cancelled(ctx, own) => return Err(cancelled_error()),
        };
        if sql::keeps_session_state(sql) {
            self.stateful.store(true, Ordering::Release);
        }
        let may_abandon =
            !sql::is_write(sql) && !self.in_tx.load(Ordering::Acquire) && !self.stateful.load(Ordering::Acquire);
        let (end, saw_result) = stream_batch(conn, sql, ctx, own, may_abandon).await;
        *self.last_used.lock() = SystemTime::now();
        let elapsed = t0.elapsed();
        let mut result = Ok(());
        match end {
            End::Complete => {}
            End::CancelledEarly => return Err(cancelled_error()),
            End::Abandon => {
                if !self.attention(&mut guard, ctx).await {
                    return Ok(());
                }
            }
            End::Cancelled => {
                self.attention(&mut guard, ctx).await;
                result = Err(cancelled_error());
                if guard.is_none() {
                    return result;
                }
            }
            End::Failed(e) => {
                if sql::is_fatal(&e) {
                    *guard = None;
                    // A read in a session without state loses nothing by running again on a new connection.
                    if retry && may_abandon && !saw_result {
                        tracing::debug!("the statement connection failed ({e}); running the batch again");
                        drop(guard);
                        return Box::pin(self.execute_inner(sql, ctx, own, false)).await;
                    }
                    if let Some(lost) = self.session_lost() {
                        ctx.notice(format!("The connection failed; {lost}"));
                    }
                    return Err(sql::map_error(e, sql));
                }
                result = Err(sql::map_error(e, sql));
            }
        }
        let Some(conn) = guard.as_mut() else { return result };
        match read_state(conn).await {
            Ok(st) => {
                self.apply_state(&st);
                if result.is_ok() && !saw_result {
                    let n = st.rowcount.unwrap_or(0).max(0) as u64;
                    let affected = if sql::is_dml(sql) || (n > 0 && sql::is_exec(sql)) { Some(n) } else { None };
                    ctx.done(affected, None, elapsed);
                }
            }
            Err(e) => {
                if sql::is_fatal(&e) {
                    *guard = None;
                }
                if result.is_ok() && !saw_result {
                    ctx.done(None, None, elapsed);
                }
            }
        }
        result
    }

    /// Runs a batch on the metadata connection, in `db` (or the database the statement connection is in).
    pub(crate) async fn meta_sets(&self, db: Option<&str>, sql: &str) -> anyhow::Result<Vec<Vec<Vec<Value>>>> {
        let want = db.map(str::to_string).or_else(|| self.db.lock().clone());
        let mut g = self.meta.lock().await;
        for attempt in 0..2 {
            if g.conn.is_none() {
                let mut c = conn::open(&self.spec).await?;
                meta::prepare(&mut c).await;
                g.conn = Some(c);
                g.db = None;
            }
            let batch = match &want {
                Some(d) if g.db.as_deref() != Some(d.as_str()) => {
                    format!("USE {};\n{sql}", Dialect::TSql.quote_ident(d))
                }
                _ => sql.to_string(),
            };
            let c = g.conn.as_mut().expect("connection");
            match collect_sets(c, &batch).await {
                Ok(sets) => {
                    if want.is_some() {
                        g.db = want.clone();
                    }
                    return Ok(sets);
                }
                Err(e) if sql::is_fatal(&e) && attempt == 0 => {
                    g.conn = None;
                }
                Err(e) => {
                    if sql::is_fatal(&e) {
                        g.conn = None;
                    }
                    // The USE may have run or not; check next time.
                    g.db = None;
                    return Err(sql::map_error(e, &batch));
                }
            }
        }
        anyhow::bail!("SQL Server metadata connection failed")
    }

    pub(crate) fn default_schema(&self) -> Option<String> {
        self.default_schema.lock().clone()
    }
}

#[async_trait]
impl Driver for MssqlDriver {
    fn kind(&self) -> DbKind {
        DbKind::SqlServer
    }

    fn info(&self) -> ServerInfo {
        self.info.lock().clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::TSql,
            object_kinds: vec![
                ObjectKind::Table,
                ObjectKind::View,
                ObjectKind::Procedure,
                ObjectKind::Function,
                ObjectKind::Trigger,
                ObjectKind::Sequence,
            ],
            edit: !self.read_only,
            transactions: true,
            // T-SQL has no EXPLAIN prefix (plans need SET SHOWPLAN_XML ON in a batch of its own).
            explain: None,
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
        if (self.read_only || ctx.read_only) && sql::is_write(sql) {
            return Err(DbError::new("This connection is read-only; the statement was not run.")
                .with_code("READ_ONLY")
                .into());
        }
        let own = CancellationToken::new();
        *self.running.lock() = Some(own.clone());
        let res = self.execute_inner(sql, ctx, &own, true).await;
        *self.running.lock() = None;
        res
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.read_only {
            anyhow::bail!("This connection is read-only");
        }
        if changes.is_empty() {
            return Ok(0);
        }
        let mut guard = self.main.lock().await;
        let conn = self.ensure_main(&mut guard, None).await?;
        let st = read_state(conn).await.map_err(|e| sql::map_error(e, ""))?;
        // Inside the user's open transaction a savepoint keeps a failure from undoing their work.
        let nested = st.trancount.unwrap_or(0) > 0;
        let begin = if nested { "SAVE TRANSACTION sag_apply" } else { "BEGIN TRANSACTION" };
        collect_sets(conn, begin).await.map_err(|e| sql::map_error(e, begin))?;
        let mut failure: Option<anyhow::Error> = None;
        let mut applied = 0u64;
        for (i, change) in changes.iter().enumerate() {
            let stmt = Dialect::TSql.change_sql(change);
            let batch = format!("{stmt};\nSELECT CAST(@@ROWCOUNT AS bigint)");
            match collect_sets(conn, &batch).await {
                Ok(sets) => {
                    let n = sets.last().and_then(|s| s.first()).and_then(|r| r.first()).and_then(|v| match v {
                        Value::Int(n) => Some(*n),
                        _ => None,
                    });
                    if n != Some(1) {
                        let n = n.map(|n| n.to_string()).unwrap_or_else(|| "an unknown number of".into());
                        failure = Some(anyhow::anyhow!(
                            "Change {} of {} would affect {n} rows instead of one; nothing was applied.\n{stmt}",
                            i + 1,
                            changes.len()
                        ));
                        break;
                    }
                    applied += 1;
                }
                Err(e) => {
                    failure = Some(sql::map_error(e, &stmt).context(format!(
                        "Change {} of {} failed; nothing was applied.\n{stmt}",
                        i + 1,
                        changes.len()
                    )));
                    break;
                }
            }
        }
        let end = match (&failure, nested) {
            (None, false) => "COMMIT TRANSACTION",
            (None, true) => "",
            (Some(_), false) => "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION",
            // A doomed transaction cannot roll back to a savepoint; the server rolls it all back at the end.
            (Some(_), true) => "IF XACT_STATE() = 1 ROLLBACK TRANSACTION sag_apply",
        };
        let end_res = if end.is_empty() { Ok(()) } else { collect_sets(conn, end).await.map(|_| ()) };
        *self.last_used.lock() = SystemTime::now();
        if let Ok(st) = read_state(conn).await {
            self.apply_state(&st);
        }
        if let Some(f) = failure {
            return Err(f);
        }
        end_res.map_err(|e| sql::map_error(e, end))?;
        Ok(applied)
    }

    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        if let Some(t) = self.running.lock().as_ref() {
            t.cancel();
        }
    }

    async fn close(&self) {
        if let Some(c) = self.main.lock().await.take() {
            let _ = c.close().await;
        }
        if let Some(c) = self.meta.lock().await.conn.take() {
            let _ = c.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_names() {
        assert_eq!(product_name(3, "16.0.4325.4"), "SQL Server 2022");
        assert_eq!(product_name(5, "12.0.2000.8"), "Azure SQL Database");
        assert_eq!(product_name(2, "99.0"), "SQL Server");
    }
}
