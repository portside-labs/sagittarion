//! sag-duckdb: DuckDB files and in-memory databases.
//!
//! DuckDB is compiled in (`bundled`, with the parquet and json extensions). Two connections share the
//! database, each on its own thread: queries stream on one (Arrow record batches, converted column by
//! column into the result store), while the sidebar's metadata, counts and saved edits use the other.
//! Cancelling interrupts the query connection.
//!
//! Attached databases other than the current one appear in the catalog as `database.schema` (the core
//! catalog types carry no database name); [`TableRef`]s are normalised back to `catalog` + `schema`
//! before SQL is generated, and the driver's own table refs set `catalog` for such databases.

mod convert;
mod exec;
mod fmt;
mod meta;
mod temp;
mod worker;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use parking_lot::Mutex;
use sag_core::*;

use crate::exec::{ConnCell, Database, ExecConn};
use crate::meta::MetaConn;
use crate::worker::Worker;

/// Opens the DuckDB database `config.path` (empty or `:memory:` for an in-memory database).
pub async fn connect(config: &ConnectionConfig) -> anyhow::Result<Arc<dyn Driver>> {
    Ok(Arc::new(DuckDbDriver::open(config).await?))
}

/// How long closing waits for a running statement to stop and the database file to be closed.
const CLOSE_WAIT: Duration = Duration::from_secs(10);

pub struct DuckDbDriver {
    exec: Worker<ExecConn>,
    meta: Worker<MetaConn>,
    interrupt: Arc<ConnCell>,
    info: ServerInfo,
    read_only: bool,
    in_tx: Arc<AtomicBool>,
    /// Set while a statement runs on the query connection.
    busy: Arc<AtomicBool>,
    /// The query connection's temporary schema, as last listed.
    temp_summary: Mutex<Option<SchemaSummary>>,
    /// Attached database names other than the current one, for splitting `database.schema`.
    databases: Mutex<Vec<String>>,
    current_db: String,
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return std::path::Path::new(&home).join(rest).to_string_lossy().into_owned();
    }
    path.to_string()
}

impl DuckDbDriver {
    pub async fn open(config: &ConnectionConfig) -> anyhow::Result<DuckDbDriver> {
        let raw_path = config.path.trim();
        let in_memory = raw_path.is_empty() || raw_path == ":memory:";
        let path = if in_memory { ":memory:".to_string() } else { expand_home(raw_path) };
        // DuckDB refuses read-only in-memory databases; those are made read-only per statement instead.
        let access_read_only = config.read_only && !in_memory;
        let db = {
            let p = path.clone();
            tokio::task::spawn_blocking(move || Database::open(&p, access_read_only))
                .await
                .context("opening the database")?
                .with_context(|| format!("could not open {path}"))?
        };
        let exec = {
            let db = db.clone();
            Worker::start("duckdb-query", move || ExecConn::connect(&db)).await?
        };
        let meta = {
            let db = db.clone();
            Worker::start("duckdb-meta", move || MetaConn::open(&db)).await?
        };
        drop(db);
        let interrupt = exec.run(|c| c.interrupter()).await?;

        let schema = config.option(opt::SCHEMA).trim().to_string();
        if !schema.is_empty() {
            let use_sql = format!("USE {}", Dialect::DuckDb.ident(&schema));
            let s2 = use_sql.clone();
            meta.run(move |m| m.conn.execute_batch(&s2))
                .await?
                .with_context(|| format!("could not use schema {schema}"))?;
            let run = Arc::new(Run::default());
            let ctx = ExecContext::new(run, use_sql.clone());
            let flag = Arc::new(AtomicBool::new(false));
            exec.run(move |c| c.execute(&use_sql, &ctx, false, &flag)).await??;
        }

        let (version, current_db, threads, memory) = meta
            .run(|m| {
                m.conn.query_row(
                    "SELECT library_version, current_database(), current_setting('threads')::VARCHAR,
                        current_setting('memory_limit')::VARCHAR FROM pragma_version()",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )
            })
            .await??;
        let databases = meta.run(|m| m.databases()).await??;

        let mut details = vec![
            ("File".to_string(), if in_memory { "in-memory".to_string() } else { path.clone() }),
            ("Access".to_string(), if config.read_only { "read-only" } else { "read-write" }.to_string()),
            ("Threads".to_string(), threads),
            ("Memory limit".to_string(), memory),
        ];
        if !schema.is_empty() {
            details.push(("Schema".to_string(), schema));
        }
        let info = ServerInfo {
            version: format!("DuckDB {}", version.trim_start_matches('v')),
            label: if in_memory { ":memory:".to_string() } else { path },
            details,
            read_only: config.read_only,
            database: Some(current_db.clone()),
        };
        Ok(DuckDbDriver {
            exec,
            meta,
            interrupt,
            info,
            read_only: config.read_only,
            in_tx: Arc::new(AtomicBool::new(false)),
            busy: Arc::new(AtomicBool::new(false)),
            temp_summary: Mutex::new(None),
            databases: Mutex::new(databases),
            current_db,
        })
    }

    /// Splits a `database.schema` name from the catalog back into catalog and schema.
    fn normalize(&self, t: &TableRef) -> TableRef {
        let mut t = t.clone();
        if t.catalog.is_none()
            && let Some((db, sc)) = t.schema.as_deref().and_then(|s| s.split_once('.'))
            && db != self.current_db
            && self.databases.lock().iter().any(|d| d == db)
        {
            let (db, sc) = (db.to_string(), sc.to_string());
            t.catalog = Some(db);
            t.schema = Some(sc);
        }
        t
    }

    fn normalize_change(&self, c: &Change) -> Change {
        match c {
            Change::Update { table, key, values } => {
                Change::Update { table: self.normalize(table), key: key.clone(), values: values.clone() }
            }
            Change::Insert { table, values } => Change::Insert { table: self.normalize(table), values: values.clone() },
            Change::Delete { table, key } => Change::Delete { table: self.normalize(table), key: key.clone() },
        }
    }
}

#[async_trait]
impl Driver for DuckDbDriver {
    fn kind(&self) -> DbKind {
        DbKind::DuckDb
    }

    fn info(&self) -> ServerInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::DuckDb,
            object_kinds: vec![
                ObjectKind::Table,
                ObjectKind::View,
                ObjectKind::Function,
                ObjectKind::Index,
                ObjectKind::Sequence,
            ],
            edit: !self.read_only,
            transactions: true,
            explain: Some("EXPLAIN "),
            sql_filter: true,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        let (mut catalog, dbs) = self.meta.run(|m| Ok::<_, anyhow::Error>((m.catalog()?, m.databases()?))).await??;
        *self.databases.lock() = dbs;
        // Temporary objects live on the query connection; ask it unless it is busy streaming.
        if !self.busy.load(Ordering::Acquire)
            && let Ok(Ok(t)) = self.exec.run(temp::summary).await
        {
            *self.temp_summary.lock() = t;
        }
        if let Some(t) = self.temp_summary.lock().clone() {
            let at = catalog.schemas.iter().position(|s| s.system).unwrap_or(catalog.schemas.len());
            catalog.schemas.insert(at, t);
        }
        Ok(catalog)
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        let req = req.clone();
        if temp::is_temp_schema(req.schema.as_deref()) {
            return self.exec.run(move |c| temp::list_objects(c, &req)).await?;
        }
        self.meta.run(move |m| m.list_objects(&req)).await?
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        let table = self.normalize(table);
        if temp::is_temp_table(&table) {
            return self.exec.run(move |c| temp::table_details(c, &table)).await?;
        }
        self.meta.run(move |m| m.table_details(&table)).await?
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        let obj = obj.clone();
        if temp::is_temp_schema(obj.schema.as_deref()) {
            return self.exec.run(move |c| temp::definition(c, &obj)).await?;
        }
        self.meta.run(move |m| m.definition(&obj)).await?
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let sql = sql.to_string();
        let job_ctx = ctx.clone();
        let read_only = self.read_only || ctx.read_only;
        let in_tx = self.in_tx.clone();
        let busy = self.busy.clone();
        let fut = self.exec.run(move |c| {
            busy.store(true, Ordering::Release);
            let r = c.execute(&sql, &job_ctx, read_only, &in_tx);
            busy.store(false, Ordering::Release);
            r
        });
        tokio::pin!(fut);
        let token = ctx.cancel_token().clone();
        let mut interrupted = false;
        loop {
            tokio::select! {
                r = &mut fut => return r?,
                _ = token.cancelled(), if !interrupted => {
                    interrupted = true;
                    self.interrupt.interrupt();
                }
            }
        }
    }

    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        let mut req = req.clone();
        req.table = self.normalize(&req.table);
        let (sql, mut key) = Dialect::DuckDb.browse_sql(&req);
        let mut ctx = ctx.clone();
        ctx.statement = sql.clone();
        ctx.max_rows = req.limit;
        self.execute(&sql, &ctx).await?;
        complete_browse_key(&req, &ctx, &mut key);
        Ok(BrowseInfo { sql, key })
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        // On the metadata connection, so a count does not wait behind a streaming query.
        let table = self.normalize(table);
        let sql = Dialect::DuckDb.count_sql(&table, filter);
        if temp::is_temp_table(&table) {
            return self.exec.run(move |c| temp::count(c, &sql)).await?;
        }
        let n: i64 = self.meta.run(move |m| m.conn.query_row(&sql, [], |r| r.get(0))).await??;
        Ok(Some(n.max(0) as u64))
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.read_only {
            bail!("this connection is read-only");
        }
        let changes: Vec<Change> = changes.iter().map(|c| self.normalize_change(c)).collect();
        if changes.iter().any(|c| temp::is_temp_table(c.table())) {
            let in_tx = self.in_tx.load(Ordering::Acquire);
            return self.exec.run(move |c| temp::apply(c, &changes, in_tx)).await?;
        }
        self.meta
            .run(move |m| {
                m.conn.execute_batch("BEGIN TRANSACTION")?;
                for (i, change) in changes.iter().enumerate() {
                    let sql = Dialect::DuckDb.change_sql(change);
                    let res = m.conn.execute(&sql, []);
                    let fail = match res {
                        Err(e) => Some(
                            anyhow::Error::new(DbError::new(e.to_string())).context(format!("change {}: {sql}", i + 1)),
                        ),
                        Ok(n) if !matches!(change, Change::Insert { .. }) && n != 1 => Some(anyhow::anyhow!(
                            "change {} affected {n} rows instead of 1, nothing was saved: {sql}",
                            i + 1
                        )),
                        Ok(_) => None,
                    };
                    if let Some(e) = fail {
                        let _ = m.conn.execute_batch("ROLLBACK");
                        return Err(e);
                    }
                }
                m.conn.execute_batch("COMMIT")?;
                Ok(changes.len() as u64)
            })
            .await?
    }

    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.interrupt.interrupt();
    }

    async fn close(&self) {
        self.interrupt.interrupt();
        // The database file is closed with the last of the two connections.
        tokio::join!(self.exec.close(CLOSE_WAIT), self.meta.close(CLOSE_WAIT));
    }
}
