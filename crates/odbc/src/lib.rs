//! sag-odbc: any database with an ODBC driver.
//!
//! The system's driver manager (unixODBC, iODBC or `odbc32.dll`) is loaded at runtime with
//! `libloading`, and the ODBC 3.x API is declared in [`ffi`], so nothing links against ODBC at build
//! time. Each connection lives on its own thread (ODBC calls block); a second connection serves the
//! sidebar's metadata, counts and saved edits while a query streams on the first. Results are read
//! with column-wise block cursors into the columnar result store.
//!
//! `config.url` is a full connection string (`Driver=…;Server=…`, anything with `=`) or a DSN name;
//! `UID`/`PWD` are appended from the config's user and password when the string has none.

mod connstr;
mod edit;
mod fetch;
mod ffi;
mod handles;
mod meta;
mod wide;
mod worker;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use sag_core::*;

pub use connstr::{build as connection_string, parse as parse_connection_string, redact as redact_connection_string};

use crate::fetch::{Active, Caps};
use crate::handles::{Conn, Env};
use crate::meta::Source;
use crate::wide::Buf;
use crate::worker::Worker;

/// Connects to the data source `config.url` names (a DSN or a connection string).
pub async fn connect(config: &ConnectionConfig) -> anyhow::Result<Arc<dyn Driver>> {
    Ok(Arc::new(OdbcDriver::open(config).await?))
}

/// The data sources the driver manager knows (user and system DSNs): `(name, description)`.
pub fn data_sources() -> anyhow::Result<Vec<(String, String)>> {
    let env = Env::new()?;
    let api = env.api;
    let w = env.wide();
    let mut out = Vec::new();
    let mut dir = ffi::SQL_FETCH_FIRST;
    loop {
        let (mut name, mut desc) = (Buf::new(1025 * w.unit), Buf::new(4097 * w.unit));
        let (mut nl, mut dl) = (0i16, 0i16);
        // SAFETY: buffer lengths are passed in characters.
        let rc = unsafe { (api.SQLDataSourcesW)(env.h, dir, name.ptr(), 1024, &mut nl, desc.ptr(), 4096, &mut dl) };
        if rc == ffi::SQL_NO_DATA {
            break;
        }
        if !ffi::ok(rc) {
            return Err(handles::error(api, w, ffi::SQL_HANDLE_ENV, env.h, "listing data sources"));
        }
        out.push((w.decode_nul(name.bytes(), nl.max(0) as usize), w.decode_nul(desc.bytes(), dl.max(0) as usize)));
        dir = ffi::SQL_FETCH_NEXT;
    }
    Ok(out)
}

/// The ODBC drivers installed (their names, as used in `Driver={…}`).
pub fn drivers() -> anyhow::Result<Vec<String>> {
    let env = Env::new()?;
    let api = env.api;
    let w = env.wide();
    let mut out = Vec::new();
    let mut dir = ffi::SQL_FETCH_FIRST;
    loop {
        let (mut desc, mut attrs) = (Buf::new(1025 * w.unit), Buf::new(4097 * w.unit));
        let (mut dl, mut al) = (0i16, 0i16);
        // SAFETY: buffer lengths are passed in characters.
        let rc = unsafe { (api.SQLDriversW)(env.h, dir, desc.ptr(), 1024, &mut dl, attrs.ptr(), 4096, &mut al) };
        if rc == ffi::SQL_NO_DATA {
            break;
        }
        if !ffi::ok(rc) {
            return Err(handles::error(api, w, ffi::SQL_HANDLE_ENV, env.h, "listing drivers"));
        }
        out.push(w.decode_nul(desc.bytes(), dl.max(0) as usize));
        dir = ffi::SQL_FETCH_NEXT;
    }
    Ok(out)
}

pub struct OdbcDriver {
    exec: Worker<Conn>,
    meta: Worker<Conn>,
    active: Arc<Active>,
    info: ServerInfo,
    src: Arc<Source>,
    caps: Caps,
    read_only: bool,
    in_tx: Arc<AtomicBool>,
}

impl OdbcDriver {
    pub async fn open(config: &ConnectionConfig) -> anyhow::Result<OdbcDriver> {
        let conn_str = connstr::build(config)?;
        let read_only = config.read_only;
        let env = tokio::task::spawn_blocking(Env::new).await.context("loading the ODBC driver manager")??;
        let connect = |name: &'static str| {
            let (env, cs) = (env.clone(), conn_str.clone());
            Worker::start(name, move || Conn::connect(&env, &cs, read_only))
        };
        let exec = connect("odbc-query").await?;
        let meta = connect("odbc-meta").await?;
        let (src, caps) = meta.run(|c| (Source::read(c), Caps::of(c))).await?;
        let src_read_only = src.read_only;

        let dsn = connstr::get(&conn_str, "DSN");
        let mut details = Vec::new();
        if let Some(d) = &dsn {
            details.push(("Data source".to_string(), d.clone()));
        }
        if !src.driver.is_empty() {
            details.push(("Driver".to_string(), format!("{} {}", src.driver, src.driver_ver).trim().to_string()));
        }
        details.push(("Driver manager".to_string(), env.api.path.clone()));
        if let Some(db) = &src.current_catalog {
            details.push(("Database".to_string(), db.clone()));
        }
        if let Some(u) = &src.user {
            details.push(("User".to_string(), u.clone()));
        }
        let label = dsn
            .or_else(|| connstr::get(&conn_str, "Database"))
            .or_else(|| connstr::get(&conn_str, "Driver"))
            .unwrap_or_else(|| src.dbms.clone());
        let info = ServerInfo {
            version: format!("{} {}", src.dbms, src.dbms_ver).trim().to_string(),
            label,
            details,
            read_only: read_only || src.read_only,
            database: src.current_catalog.clone(),
        };
        Ok(OdbcDriver {
            exec,
            meta,
            active: Arc::new(Active::default()),
            info,
            src: Arc::new(src),
            caps,
            read_only: read_only || src_read_only,
            in_tx: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn run_query(&self, sql: String, ctx: &ExecContext, skip: u64) -> anyhow::Result<()> {
        if (self.read_only || ctx.read_only) && !fetch::read_only_allows(&sql) {
            return Err(DbError::new(format!(
                "{} is not allowed: this connection (or statement) is read-only",
                fetch::first_keyword(&sql)
            ))
            .into());
        }
        let job_ctx = ctx.clone();
        let (caps, active, in_tx) = (self.caps, self.active.clone(), self.in_tx.clone());
        let fut = self.exec.run(move |c| fetch::execute(c, caps, &active, &sql, &job_ctx, skip, &in_tx));
        tokio::pin!(fut);
        let token = ctx.cancel_token().clone();
        let mut cancelled = false;
        loop {
            tokio::select! {
                r = &mut fut => return r?,
                _ = token.cancelled(), if !cancelled => {
                    cancelled = true;
                    self.active.cancel();
                }
            }
        }
    }
}

#[async_trait]
impl Driver for OdbcDriver {
    fn kind(&self) -> DbKind {
        DbKind::Odbc
    }

    fn info(&self) -> ServerInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Generic,
            object_kinds: meta::object_kinds(&self.src),
            // Only tables with a primary key can be edited (see `table_details`'s key columns).
            edit: !self.read_only,
            transactions: self.src.transactions,
            explain: None,
            sql_filter: true,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        let src = self.src.clone();
        self.meta.run(move |c| meta::catalog(c, &src)).await?
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        let (src, req) = (self.src.clone(), req.clone());
        self.meta.run(move |c| meta::list_objects(c, &src, &req)).await?
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        let (src, table) = (self.src.clone(), table.clone());
        self.meta.run(move |c| meta::table_details(c, &src, &table)).await?
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        let (src, obj) = (self.src.clone(), obj.clone());
        self.meta.run(move |c| meta::definition(c, &src, &obj)).await?
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        self.run_query(sql.to_string(), ctx, 0).await
    }

    /// `SELECT *` with the source's own quoting; the data source may have no `LIMIT`/`OFFSET`, so the
    /// limit is the row limit and the offset is skipped while reading.
    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        let mut sql = format!("SELECT * FROM {}", self.src.qualified(&req.table));
        if let Some(f) = req.filter.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
            sql.push_str(" WHERE ");
            sql.push_str(f);
        }
        if !req.order_by.is_empty() {
            let parts: Vec<String> = req
                .order_by
                .iter()
                .map(|(c, d)| format!("{} {}", self.src.ident(c), if *d == SortDir::Desc { "DESC" } else { "ASC" }))
                .collect();
            sql.push_str(" ORDER BY ");
            sql.push_str(&parts.join(", "));
        }
        let mut ctx = ctx.clone();
        ctx.statement = sql.clone();
        ctx.max_rows = req.limit;
        self.run_query(sql.clone(), &ctx, req.offset).await?;
        let mut key = Vec::new();
        complete_browse_key(req, &ctx, &mut key);
        Ok(BrowseInfo { sql, key })
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        let mut sql = format!("SELECT COUNT(*) FROM {}", self.src.qualified(table));
        if let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) {
            sql.push_str(" WHERE ");
            sql.push_str(f);
        }
        let rows = self.meta.run(move |c| meta::query_text(c, &sql)).await??;
        Ok(rows.first().and_then(|r| r.first()).and_then(|v| v.as_deref()).and_then(|v| v.trim().parse::<u64>().ok()))
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.read_only {
            bail!("this connection is read-only");
        }
        let (src, changes) = (self.src.clone(), changes.to_vec());
        self.meta.run(move |c| edit::apply(c, &src, &changes)).await?
    }

    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.active.cancel();
    }

    async fn close(&self) {
        self.active.cancel();
        self.exec.close();
        self.meta.close();
    }
}
