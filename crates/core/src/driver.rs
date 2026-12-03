//! The [`Driver`] trait: what every database backend gives the app.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::dialect::Dialect;
use crate::kind::DbKind;
use crate::result::{ExecContext, Outcome, Run};
use crate::schema::*;
use crate::value::{Cell, Value};

/// Facts about the open database, for the status bar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// e.g. "PostgreSQL 16.3", "SQLite 3.50.4".
    pub version: String,
    /// What is open: "app on db.example.com", a file path...
    pub label: String,
    /// Extra facts in display order.
    pub details: Vec<(String, String)>,
    pub read_only: bool,
    /// The database the session is in, where that is a thing.
    pub database: Option<String>,
}

/// What a driver supports; the UI shows or hides features from this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub dialect: Dialect,
    /// Object groups the sidebar shows under each schema, in order.
    pub object_kinds: Vec<ObjectKind>,
    /// `apply` is implemented: staged edits can be saved.
    pub edit: bool,
    /// BEGIN/COMMIT/ROLLBACK mean something; the status bar shows an open transaction.
    pub transactions: bool,
    /// Prefix that turns a statement into its plan, e.g. `EXPLAIN `.
    pub explain: Option<&'static str>,
    /// Whether filters in data tabs are SQL `WHERE` clauses (false: a JSON filter, MongoDB).
    pub sql_filter: bool,
}

impl Capabilities {
    pub fn sql(dialect: Dialect) -> Self {
        Capabilities {
            dialect,
            object_kinds: vec![ObjectKind::Table, ObjectKind::View],
            edit: true,
            transactions: true,
            explain: Some("EXPLAIN "),
            sql_filter: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortDir {
    Asc,
    Desc,
}

/// A page of a table's rows, as the data tab asks for it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BrowseRequest {
    pub table: TableRef,
    pub offset: u64,
    /// `None` reads every row (streamed).
    pub limit: Option<u64>,
    pub order_by: Vec<(String, SortDir)>,
    /// A `WHERE` clause for SQL databases, a JSON filter for MongoDB.
    pub filter: Option<String>,
    /// Columns that identify rows (from [`TableDetails::key_columns`]). A rowid pseudo column among them
    /// is selected as a hidden column.
    pub key_columns: Vec<String>,
    /// The rowid pseudo column, when that is the key.
    pub rowid: Option<String>,
}

/// How a browse result's rows map back to the table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BrowseInfo {
    /// The statement that was run, for the status bar and "open in query tab".
    pub sql: String,
    /// For each key column: its name in the table and its index in the result.
    pub key: Vec<(String, usize)>,
}

/// A staged edit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Change {
    Update { table: TableRef, key: Vec<(String, Value)>, values: Vec<(String, Value)> },
    Insert { table: TableRef, values: Vec<(String, Value)> },
    Delete { table: TableRef, key: Vec<(String, Value)> },
}

impl Change {
    pub fn table(&self) -> &TableRef {
        match self {
            Change::Update { table, .. } | Change::Insert { table, .. } | Change::Delete { table, .. } => table,
        }
    }
}

/// A database backend.
///
/// Drivers are shared (`Arc<dyn Driver>`) and called concurrently: the sidebar may list objects while a
/// query streams. Drivers serialize what must be serialized themselves (usually by keeping a second
/// connection for metadata).
#[async_trait]
pub trait Driver: Send + Sync {
    fn kind(&self) -> DbKind;

    fn info(&self) -> ServerInfo;

    fn capabilities(&self) -> Capabilities {
        Capabilities::sql(self.kind().dialect())
    }

    /// Schemas and object counts.
    async fn catalog(&self) -> anyhow::Result<Catalog>;

    /// Objects of one kind in one schema.
    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>>;

    /// Columns, keys, indexes, foreign keys and triggers of one table or view.
    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails>;

    /// The source of a function, trigger, view, index...
    async fn definition(&self, _obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    /// Runs one statement (or, for MongoDB and Redis, one command), writing what it produces into `ctx`:
    /// `ctx.rows(...)` for each result with rows, `ctx.done(...)` for a statement without. A statement that
    /// yields several result sets (stored procedures) writes several. Errors are returned, not written.
    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()>;

    /// Reads a page of a table into `ctx`. The default writes a SELECT in the driver's dialect.
    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        let dialect = self.capabilities().dialect;
        let (sql, mut key) = dialect.browse_sql(req);
        let mut ctx = ctx.clone();
        ctx.statement = sql.clone();
        ctx.max_rows = req.limit;
        self.execute(&sql, &ctx).await?;
        complete_browse_key(req, &ctx, &mut key);
        Ok(BrowseInfo { sql, key })
    }

    /// Rows in a table, optionally filtered. The default runs `SELECT COUNT(*)`.
    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        let dialect = self.capabilities().dialect;
        let sql = dialect.count_sql(table, filter);
        let rows = query_values(self, &sql).await?;
        Ok(rows.first().and_then(|r| r.first()).and_then(|v| match v {
            Value::Int(i) => Some(*i as u64),
            Value::UInt(u) => Some(*u),
            Value::Float(f) => Some(*f as u64),
            Value::Text(s) => s.trim().parse().ok(),
            _ => None,
        }))
    }

    /// Applies staged edits in one transaction; every update and delete must touch exactly one row or
    /// nothing is applied. Returns how many changes were applied.
    async fn apply(&self, _changes: &[Change]) -> anyhow::Result<u64> {
        anyhow::bail!("{} connections cannot save edits", self.kind())
    }

    /// Whether the session is inside an explicit transaction.
    fn in_transaction(&self) -> bool {
        false
    }

    /// Asks the server to stop whatever this connection is running. Best effort; also cancel the run's token.
    fn cancel(&self) {}

    async fn close(&self) {}
}

/// Adds to `key` each of the request's key columns found by name in the last result written to `ctx`.
/// For drivers that override [`Driver::browse`].
pub fn complete_browse_key(req: &BrowseRequest, ctx: &ExecContext, key: &mut Vec<(String, usize)>) {
    let Some(Outcome::Rows(rs)) = ctx.run.outcomes().into_iter().rev().find(|o| matches!(o, Outcome::Rows(_))) else {
        return;
    };
    for k in &req.key_columns {
        if key.iter().any(|(n, _)| n == k) {
            continue;
        }
        if let Some(i) = rs.columns.iter().position(|c| !c.hidden && &c.name == k) {
            key.push((k.clone(), i));
        }
    }
}

/// Runs `sql` and collects every row of its first result as owned values. For small metadata queries.
pub async fn query_values<D: Driver + ?Sized>(driver: &D, sql: &str) -> anyhow::Result<Vec<Vec<Value>>> {
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), sql);
    driver.execute(sql, &ctx).await?;
    for o in run.outcomes() {
        if let Outcome::Rows(rs) = o {
            let snap = rs.snapshot();
            let mut out = Vec::with_capacity(snap.rows as usize);
            snap.for_each_row(|_, b, r| out.push((0..b.columns.len()).map(|c| b.cell(r, c).to_value()).collect()));
            return Ok(out);
        }
    }
    Ok(Vec::new())
}

/// Runs statements one after another into `run`, recording an [`Outcome`] for each. Stops at the first
/// error (or when cancelled). Marks the run finished.
pub async fn run_statements(
    driver: Arc<dyn Driver>,
    statements: Vec<String>,
    run: Arc<Run>,
    max_rows: Option<u64>,
    read_only: bool,
) {
    for stmt in statements {
        if run.is_cancelled() {
            break;
        }
        let ctx = ExecContext { run: run.clone(), statement: stmt.clone(), max_rows, read_only };
        let t0 = Instant::now();
        let before = run.outcome_count();
        let res = tokio_util_select(&run, driver.execute(&stmt, &ctx)).await;
        match res {
            Some(Ok(())) => {
                if run.outcome_count() == before {
                    run.push_outcome(Outcome::Done {
                        statement: stmt,
                        affected: None,
                        message: None,
                        elapsed: t0.elapsed(),
                    });
                }
            }
            Some(Err(e)) => {
                let position = crate::error::error_position(&e);
                run.push_outcome(Outcome::Error {
                    statement: stmt,
                    error: crate::error::error_message(&e),
                    position,
                    elapsed: t0.elapsed(),
                });
                break;
            }
            None => {
                // Cancelled: the driver was told to stop; give it a moment to unwind, then move on.
                driver.cancel();
                run.push_outcome(Outcome::Error {
                    statement: stmt,
                    error: "Cancelled".into(),
                    position: None,
                    elapsed: t0.elapsed(),
                });
                break;
            }
        }
    }
    run.finish();
}

/// Awaits `fut`, or returns `None` if the run is cancelled and the driver does not stop by itself within a
/// grace period (most drivers notice the token and finish cleanly, keeping the rows they have).
async fn tokio_util_select<T>(run: &Run, fut: impl std::future::Future<Output = T>) -> Option<T> {
    let token = run.cancel.clone();
    let mut fut = std::pin::pin!(fut);
    tokio::select! {
        v = &mut fut => Some(v),
        _ = async {
            token.cancelled().await;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        } => None,
    }
}

/// Reads a cell as text for metadata queries.
pub fn cell_string(c: Cell<'_>) -> Option<String> {
    if c.is_null() { None } else { Some(c.to_plain()) }
}

/// Reads an owned value as text for metadata queries.
pub fn value_string(v: &Value) -> Option<String> {
    if v.is_null() { None } else { Some(v.to_plain()) }
}

/// Reads an owned value as an integer for metadata queries.
pub fn value_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::UInt(u) => Some(*u as i64),
        Value::Float(f) => Some(*f as i64),
        Value::Bool(b) => Some(*b as i64),
        Value::Text(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Reads an owned value as a boolean for metadata queries.
pub fn value_bool(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Int(i) => *i != 0,
        Value::UInt(u) => *u != 0,
        Value::Text(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "t" | "true" | "1" | "yes" | "y"),
        _ => false,
    }
}
