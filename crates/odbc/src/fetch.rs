//! Running statements and streaming their results with block cursors.
//!
//! Columns are bound column-wise (`SQLBindCol`, `SQL_ATTR_ROW_ARRAY_SIZE`): integers as `SQL_C_SBIGINT`,
//! floats as `SQL_C_DOUBLE`, bits as `SQL_C_BIT`, text as `SQL_C_WCHAR` into bounded buffers, exact
//! types (decimals, dates, times, intervals, GUIDs) as ASCII text in the driver's canonical form.
//! Long columns (and values longer than the size the driver declared) are read with `SQLGetData`:
//! within the block when the driver allows it (`SQL_GD_BLOCK` + `SQLSetPos`), otherwise one row at a
//! time.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use parking_lot::Mutex;
use sag_core::{ColumnMeta, DbError, ExecContext, RowWriter, ValueKind};

use crate::ffi::{self, Handle, Len, ok, pick};
use crate::handles::{Conn, Stmt};
use crate::wide::{Buf, Wide};

/// Text bound in blocks for long columns, in characters; longer values are re-read with `SQLGetData`.
const LONG_CHARS: usize = 1024;
const LONG_BYTES: usize = 4096;
/// Upper bound for the bound buffers of one rowset.
const ROWSET_BYTES: usize = 16 << 20;
const MAX_ROWSET: usize = 1024;

/// What the driver allows around `SQLGetData`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Caps {
    /// `SQLGetData` on any column, bound columns included, inside a block cursor after `SQLSetPos`.
    pub(crate) refetch: bool,
    /// `SQLGetData` on columns before the last bound one.
    pub(crate) any_column: bool,
    /// `SQLGetData` on bound columns, in any order (single-row fetches).
    pub(crate) bound_get: bool,
    /// Values never exceed the column sizes the driver declares. Not so for SQLite, which ignores
    /// `VARCHAR(n)`; there a value longer than its buffer must be re-read whole.
    pub(crate) sizes_trusted: bool,
}

impl Caps {
    pub(crate) fn of(conn: &Conn) -> Caps {
        let gd = conn.info_u32(ffi::SQL_GETDATA_EXTENSIONS).unwrap_or(0);
        let fo = conn.info_u32(ffi::SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES1).unwrap_or(0);
        let all = ffi::SQL_GD_ANY_COLUMN | ffi::SQL_GD_ANY_ORDER | ffi::SQL_GD_BLOCK | ffi::SQL_GD_BOUND;
        let bound = ffi::SQL_GD_ANY_COLUMN | ffi::SQL_GD_ANY_ORDER | ffi::SQL_GD_BOUND;
        Caps {
            refetch: gd & all == all && fo & ffi::SQL_CA1_POS_POSITION != 0,
            any_column: gd & ffi::SQL_GD_ANY_COLUMN != 0,
            bound_get: gd & bound == bound,
            sizes_trusted: !conn
                .info_str(ffi::SQL_DBMS_NAME)
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains("sqlite"),
        }
    }
}

/// The statement running on the query connection, for `SQLCancel` from another thread.
#[derive(Default)]
pub(crate) struct Active {
    h: Mutex<usize>,
}

impl Active {
    fn set(&self, h: Handle) -> ActiveGuard<'_> {
        *self.h.lock() = h as usize;
        ActiveGuard(self)
    }

    /// Asks the driver to stop the running statement.
    pub(crate) fn cancel(&self) {
        let h = self.h.lock();
        if *h != 0
            && let Ok(api) = ffi::api()
        {
            // SAFETY: the handle stays allocated while it is registered here (the guard clears it,
            // under this lock, before the statement is freed). SQLCancel may be called from any thread.
            unsafe { (api.SQLCancel)(*h as Handle) };
        }
    }
}

struct ActiveGuard<'a>(&'a Active);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        *self.0.h.lock() = 0;
    }
}

/// The first keyword of a statement, upper-cased, skipping comments.
pub(crate) fn first_keyword(sql: &str) -> String {
    let mut s = sql.trim_start();
    loop {
        if let Some(r) = s.strip_prefix("--") {
            s = r.split_once('\n').map(|x| x.1).unwrap_or("").trim_start();
        } else if let Some(r) = s.strip_prefix("/*") {
            s = r.split_once("*/").map(|x| x.1).unwrap_or("").trim_start();
        } else {
            break;
        }
    }
    s.chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_uppercase()
}

/// Statements a read-only connection runs: queries and session commands, nothing that writes.
pub(crate) fn read_only_allows(sql: &str) -> bool {
    matches!(
        first_keyword(sql).as_str(),
        "SELECT"
            | "WITH"
            | "SHOW"
            | "EXPLAIN"
            | "DESCRIBE"
            | "DESC"
            | "VALUES"
            | "TABLE"
            | "USE"
            | "SET"
            | "BEGIN"
            | "START"
            | "COMMIT"
            | "ROLLBACK"
            | "END"
            | "PRAGMA"
            | "HELP"
            | ""
    )
}

/// Runs one statement and writes every result it produces into `ctx`. `skip` drops that many rows of
/// the first result first (paging for data sources without `OFFSET`).
pub(crate) fn execute(
    conn: &Conn,
    caps: Caps,
    active: &Active,
    sql: &str,
    ctx: &ExecContext,
    skip: u64,
    in_tx: &AtomicBool,
) -> anyhow::Result<()> {
    let stmt = conn.stmt()?;
    let _running = active.set(stmt.h);
    let t0 = Instant::now();
    let rc = stmt.exec_direct(sql);
    if !ok(rc) && rc != ffi::SQL_NO_DATA {
        if ctx.is_cancelled() {
            return Err(DbError::new("Cancelled").with_code("HY008").into());
        }
        stmt.check(rc, "running the statement")?;
    }
    if rc == ffi::SQL_SUCCESS_WITH_INFO {
        notices(&stmt, ctx);
    }
    match first_keyword(sql).as_str() {
        "BEGIN" | "START" => in_tx.store(true, Ordering::Release),
        "COMMIT" | "ROLLBACK" | "END" | "ABORT" => in_tx.store(false, Ordering::Release),
        _ => {}
    }
    let mut first = true;
    let mut skip = skip;
    loop {
        let ncols = if first && rc == ffi::SQL_NO_DATA { 0 } else { stmt.num_cols()? };
        if ncols > 0 {
            let stopped = stream(&stmt, caps, ctx, ncols, std::mem::take(&mut skip))?;
            if stopped {
                // Rows left unread at the limit: closing the cursor discards them (and any later results).
                break;
            }
        } else {
            let affected = if first && rc == ffi::SQL_NO_DATA { Some(0) } else { stmt.row_count() };
            ctx.done(affected, None, t0.elapsed());
        }
        first = false;
        if ctx.is_cancelled() {
            break;
        }
        let rc = stmt.more_results();
        if rc == ffi::SQL_NO_DATA {
            break;
        }
        if !ok(rc) && ctx.is_cancelled() {
            break;
        }
        stmt.check(rc, "reading the next result")?;
        if rc == ffi::SQL_SUCCESS_WITH_INFO {
            notices(&stmt, ctx);
        }
    }
    Ok(())
}

/// Informational messages (PRINT, NOTICE...) as run notices.
fn notices(stmt: &Stmt, ctx: &ExecContext) {
    for d in stmt.diagnostics() {
        if d.state != "01004" && d.state != "01S02" && !d.message.is_empty() {
            ctx.run.push_notice(d.message);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    I64,
    U64,
    F64,
    F32,
    Bit,
    /// `SQL_C_WCHAR`; `units` includes the terminator.
    WText {
        units: usize,
        long: bool,
    },
    /// `SQL_C_CHAR` for values that are ASCII in any code page (numbers, dates, GUIDs).
    AText {
        bytes: usize,
        decimal: bool,
    },
    Bin {
        bytes: usize,
        long: bool,
    },
}

impl Plan {
    fn c_type(self, unit: usize) -> i16 {
        match self {
            Plan::I64 => ffi::SQL_C_SBIGINT,
            Plan::U64 => ffi::SQL_C_UBIGINT,
            Plan::F64 => ffi::SQL_C_DOUBLE,
            Plan::F32 => ffi::SQL_C_FLOAT,
            Plan::Bit => ffi::SQL_C_BIT,
            Plan::WText { .. } if unit == 1 => ffi::SQL_C_CHAR,
            Plan::WText { .. } => ffi::SQL_C_WCHAR,
            Plan::AText { .. } => ffi::SQL_C_CHAR,
            Plan::Bin { .. } => ffi::SQL_C_BINARY,
        }
    }

    fn elem(self, unit: usize) -> usize {
        match self {
            Plan::I64 | Plan::U64 | Plan::F64 => 8,
            Plan::F32 => 4,
            Plan::Bit => 1,
            Plan::WText { units, .. } => units * unit,
            Plan::AText { bytes, .. } => bytes,
            Plan::Bin { bytes, .. } => bytes,
        }
    }

    fn long(self) -> bool {
        matches!(self, Plan::WText { long: true, .. } | Plan::Bin { long: true, .. })
    }
}

/// A result column as the driver describes it.
#[derive(Debug, Clone)]
pub(crate) struct Described {
    pub(crate) name: String,
    pub(crate) sql_type: i16,
    pub(crate) size: usize,
    pub(crate) type_name: String,
    pub(crate) unsigned: bool,
}

fn describe(stmt: &Stmt, col: u16) -> anyhow::Result<Described> {
    let w = stmt.w;
    let mut cap: i16 = 256;
    loop {
        let mut name = Buf::new((cap as usize + 1) * w.unit);
        let (mut len, mut sql_type, mut size, mut digits, mut nullable) = (0i16, 0i16, 0usize, 0i16, 0i16);
        // SAFETY: the name buffer holds `cap + 1` characters.
        let rc = unsafe {
            (pick!(w, stmt.api, SQLDescribeCol, SQLDescribeColW))(
                stmt.h,
                col,
                name.ptr(),
                cap,
                &mut len,
                &mut sql_type,
                &mut size,
                &mut digits,
                &mut nullable,
            )
        };
        stmt.check(rc, "describing a result column")?;
        if len >= cap && cap < 4096 {
            cap = len + 1;
            continue;
        }
        let name = w.decode_nul(name.bytes(), len.max(0) as usize);
        let type_name = col_attr_str(stmt, col, ffi::SQL_DESC_TYPE_NAME).unwrap_or_default();
        let unsigned = col_attr_num(stmt, col, ffi::SQL_DESC_UNSIGNED).is_some_and(|v| v != 0);
        return Ok(Described { name, sql_type, size, type_name, unsigned });
    }
}

fn col_attr_str(stmt: &Stmt, col: u16, field: u16) -> Option<String> {
    let mut buf = Buf::new(512);
    let mut len = 0i16;
    let mut num: Len = 0;
    // SAFETY: the buffer length is in bytes.
    let rc = unsafe {
        (pick!(stmt.w, stmt.api, SQLColAttribute, SQLColAttributeW))(
            stmt.h,
            col,
            field,
            buf.ptr(),
            504,
            &mut len,
            &mut num,
        )
    };
    ok(rc).then(|| stmt.w.decode_nul(buf.bytes(), (len.max(0) as usize) / stmt.w.unit))
}

fn col_attr_num(stmt: &Stmt, col: u16, field: u16) -> Option<Len> {
    let mut len = 0i16;
    let mut num: Len = 0;
    // SAFETY: numeric attribute into `num`.
    let rc = unsafe {
        (pick!(stmt.w, stmt.api, SQLColAttribute, SQLColAttributeW))(
            stmt.h,
            col,
            field,
            std::ptr::null_mut(),
            0,
            &mut len,
            &mut num,
        )
    };
    ok(rc).then_some(num)
}

/// The SQL type name for a type code, when the driver gives none.
pub(crate) fn sql_type_name(t: i16) -> &'static str {
    match t {
        ffi::SQL_CHAR => "CHAR",
        ffi::SQL_VARCHAR => "VARCHAR",
        ffi::SQL_LONGVARCHAR => "LONGVARCHAR",
        ffi::SQL_WCHAR => "WCHAR",
        ffi::SQL_WVARCHAR => "WVARCHAR",
        ffi::SQL_WLONGVARCHAR => "WLONGVARCHAR",
        ffi::SQL_DECIMAL => "DECIMAL",
        ffi::SQL_NUMERIC => "NUMERIC",
        ffi::SQL_SMALLINT => "SMALLINT",
        ffi::SQL_INTEGER => "INTEGER",
        ffi::SQL_REAL => "REAL",
        ffi::SQL_FLOAT => "FLOAT",
        ffi::SQL_DOUBLE => "DOUBLE",
        ffi::SQL_BIT => "BIT",
        ffi::SQL_TINYINT => "TINYINT",
        ffi::SQL_BIGINT => "BIGINT",
        ffi::SQL_BINARY => "BINARY",
        ffi::SQL_VARBINARY => "VARBINARY",
        ffi::SQL_LONGVARBINARY => "LONGVARBINARY",
        ffi::SQL_TYPE_DATE | ffi::SQL_DATETIME => "DATE",
        ffi::SQL_TYPE_TIME | ffi::SQL_TIME | ffi::SQL_SS_TIME2 => "TIME",
        ffi::SQL_TYPE_TIMESTAMP | ffi::SQL_TIMESTAMP => "TIMESTAMP",
        ffi::SQL_TYPE_TIME_WITH_TIMEZONE => "TIME WITH TIME ZONE",
        ffi::SQL_TYPE_TIMESTAMP_WITH_TIMEZONE | ffi::SQL_SS_TIMESTAMPOFFSET => "TIMESTAMP WITH TIME ZONE",
        ffi::SQL_GUID => "GUID",
        ffi::SQL_SS_XML => "XML",
        t if (ffi::SQL_INTERVAL_FIRST..=ffi::SQL_INTERVAL_LAST).contains(&t) => "INTERVAL",
        _ => "UNKNOWN",
    }
}

/// The value kind for an ODBC type code (and, for text, the type name: JSON, UUID...).
pub(crate) fn value_kind(sql_type: i16, type_name: &str) -> ValueKind {
    match sql_type {
        ffi::SQL_TINYINT | ffi::SQL_SMALLINT | ffi::SQL_INTEGER | ffi::SQL_BIGINT => ValueKind::Int,
        ffi::SQL_REAL | ffi::SQL_FLOAT | ffi::SQL_DOUBLE => ValueKind::Float,
        ffi::SQL_BIT => ValueKind::Bool,
        ffi::SQL_DECIMAL | ffi::SQL_NUMERIC => ValueKind::Decimal,
        ffi::SQL_TYPE_DATE | ffi::SQL_DATETIME => ValueKind::Date,
        ffi::SQL_TYPE_TIME | ffi::SQL_TIME | ffi::SQL_SS_TIME2 | ffi::SQL_TYPE_TIME_WITH_TIMEZONE => ValueKind::Time,
        ffi::SQL_TYPE_TIMESTAMP
        | ffi::SQL_TIMESTAMP
        | ffi::SQL_TYPE_TIMESTAMP_WITH_TIMEZONE
        | ffi::SQL_SS_TIMESTAMPOFFSET => ValueKind::Timestamp,
        t if (ffi::SQL_INTERVAL_FIRST..=ffi::SQL_INTERVAL_LAST).contains(&t) => ValueKind::Interval,
        ffi::SQL_GUID => ValueKind::Uuid,
        ffi::SQL_BINARY | ffi::SQL_VARBINARY | ffi::SQL_LONGVARBINARY => ValueKind::Binary,
        // Text and driver-specific types: the type name says more (jsonb, uuid, and SQLite's declared
        // types, which its driver reports as text).
        _ => match ValueKind::from_type_name(type_name) {
            ValueKind::Other if is_text(sql_type) => ValueKind::Text,
            k => k,
        },
    }
}

fn is_text(t: i16) -> bool {
    matches!(
        t,
        ffi::SQL_CHAR
            | ffi::SQL_VARCHAR
            | ffi::SQL_LONGVARCHAR
            | ffi::SQL_WCHAR
            | ffi::SQL_WVARCHAR
            | ffi::SQL_WLONGVARCHAR
    )
}

fn plan(d: &Described, unit: usize) -> Plan {
    // Characters to units: UTF-32 always fits; UTF-16 and UTF-8 get headroom for wider characters (a
    // value that still does not fit is re-read whole).
    let text_units = |n: usize| match unit {
        4 => n + 1,
        2 => (n * 2).min(n + 256) + 1,
        _ => (n * 4).min(n + 1024) + 1,
    };
    match d.sql_type {
        ffi::SQL_TINYINT | ffi::SQL_SMALLINT | ffi::SQL_INTEGER => Plan::I64,
        ffi::SQL_BIGINT => {
            if d.unsigned {
                Plan::U64
            } else {
                Plan::I64
            }
        }
        ffi::SQL_REAL => Plan::F32,
        ffi::SQL_FLOAT | ffi::SQL_DOUBLE => Plan::F64,
        ffi::SQL_BIT => Plan::Bit,
        ffi::SQL_DECIMAL | ffi::SQL_NUMERIC => {
            let n = if d.size == 0 || d.size > 1000 { 64 } else { d.size + 4 };
            Plan::AText { bytes: n.max(24), decimal: true }
        }
        ffi::SQL_TYPE_DATE
        | ffi::SQL_DATETIME
        | ffi::SQL_TYPE_TIME
        | ffi::SQL_TIME
        | ffi::SQL_SS_TIME2
        | ffi::SQL_TYPE_TIMESTAMP
        | ffi::SQL_TIMESTAMP
        | ffi::SQL_TYPE_TIME_WITH_TIMEZONE
        | ffi::SQL_TYPE_TIMESTAMP_WITH_TIMEZONE
        | ffi::SQL_SS_TIMESTAMPOFFSET
        | ffi::SQL_GUID => Plan::AText { bytes: 64, decimal: false },
        t if (ffi::SQL_INTERVAL_FIRST..=ffi::SQL_INTERVAL_LAST).contains(&t) => {
            Plan::AText { bytes: 96, decimal: false }
        }
        ffi::SQL_CHAR | ffi::SQL_VARCHAR | ffi::SQL_WCHAR | ffi::SQL_WVARCHAR if (1..=4000).contains(&d.size) => {
            Plan::WText { units: text_units(d.size), long: false }
        }
        ffi::SQL_BINARY | ffi::SQL_VARBINARY if (1..=8000).contains(&d.size) => {
            Plan::Bin { bytes: d.size, long: false }
        }
        ffi::SQL_BINARY | ffi::SQL_VARBINARY | ffi::SQL_LONGVARBINARY => Plan::Bin { bytes: LONG_BYTES, long: true },
        _ => Plan::WText { units: text_units(LONG_CHARS), long: true },
    }
}

struct Col {
    plan: Plan,
    /// Bound with `SQLBindCol` (otherwise read with `SQLGetData`).
    bound: bool,
    elem: usize,
    data: Buf,
    ind: Vec<Len>,
}

/// Reads the current result into one result set. Returns `true` when reading stopped with rows left
/// (row limit), `false` when the result was read to its end (or the run was cancelled).
fn stream(stmt: &Stmt, caps: Caps, ctx: &ExecContext, ncols: usize, mut skip: u64) -> anyhow::Result<bool> {
    let unit = stmt.w.unit;
    let described = (1..=ncols).map(|c| describe(stmt, c as u16)).collect::<anyhow::Result<Vec<_>>>()?;
    let plans: Vec<Plan> = described.iter().map(|d| plan(d, unit)).collect();
    let metas: Vec<ColumnMeta> = described
        .iter()
        .map(|d| {
            let type_name =
                if d.type_name.is_empty() { sql_type_name(d.sql_type).to_string() } else { d.type_name.clone() };
            let kind = value_kind(d.sql_type, &type_name);
            let mut m = ColumnMeta::new(d.name.clone(), type_name, kind);
            m.hidden = m.name.starts_with("__sag_");
            m
        })
        .collect();

    // Block cursors, unless values longer than their buffers may come (long columns, or a source
    // that does not hold to declared sizes) and the driver cannot re-read them inside a block: then
    // one row per fetch, re-reading long values with SQLGetData.
    let has_long = plans.iter().any(|p| p.long());
    let block = caps.refetch || (!has_long && caps.sizes_trusted);
    let first_long = plans.iter().position(|p| p.long()).unwrap_or(ncols);
    let bound: Vec<bool> =
        plans.iter().enumerate().map(|(i, p)| block || (!p.long() && (caps.any_column || i < first_long))).collect();
    let row_bytes: usize = plans.iter().zip(&bound).filter(|(_, b)| **b).map(|(p, _)| p.elem(unit) + 8).sum();
    let mut rows = if block { (ROWSET_BYTES / row_bytes.max(1)).clamp(1, MAX_ROWSET) } else { 1 };
    if let Some(m) = ctx.max_rows {
        rows = rows.min((m + skip + 1).min(MAX_ROWSET as u64) as usize).max(1);
    }

    let mut cols: Vec<Col> = plans
        .iter()
        .zip(&bound)
        .map(|(p, b)| {
            let elem = p.elem(unit);
            Col {
                plan: *p,
                bound: *b,
                elem,
                data: Buf::new(if *b { elem * rows } else { 8 }),
                ind: vec![0; if *b { rows } else { 1 }],
            }
        })
        .collect();

    // SAFETY: the buffers and the fetched counter outlive every fetch below; they are unbound before return.
    let mut fetched: Box<ffi::ULen> = Box::new(0);
    stmt.check(stmt.set_attr_usize(ffi::SQL_ATTR_ROW_BIND_TYPE, ffi::SQL_BIND_BY_COLUMN), "binding columns")?;
    let rc = stmt.set_attr_usize(ffi::SQL_ATTR_ROW_ARRAY_SIZE, rows);
    if !ok(rc) {
        // Drivers without block cursors: one row at a time.
        rows = 1;
        stmt.set_attr_usize(ffi::SQL_ATTR_ROW_ARRAY_SIZE, 1);
    }
    stmt.check(
        stmt.set_attr_ptr(ffi::SQL_ATTR_ROWS_FETCHED_PTR, (&mut *fetched as *mut ffi::ULen).cast()),
        "binding columns",
    )?;
    let unbind = Unbind(stmt);
    for (i, c) in cols.iter_mut().enumerate() {
        if c.bound {
            // SAFETY: `data` holds `elem * rows` bytes and `ind` `rows` indicators.
            let rc = unsafe {
                (stmt.api.SQLBindCol)(
                    stmt.h,
                    (i + 1) as u16,
                    c.plan.c_type(unit),
                    c.data.ptr(),
                    c.elem as Len,
                    c.ind.as_mut_ptr(),
                )
            };
            stmt.check(rc, "binding a column")?;
        }
    }

    let mut w = ctx.rows(metas);
    let mut reader =
        Reader { stmt, w: stmt.w, s: String::new(), bytes: Vec::new(), scratch: Buf::new(8192), warned: false, caps };
    let mut more = false;
    'fetch: loop {
        if ctx.is_cancelled() {
            break;
        }
        // SAFETY: an open cursor with bound buffers.
        let rc = unsafe { (stmt.api.SQLFetch)(stmt.h) };
        if rc == ffi::SQL_NO_DATA {
            break;
        }
        if !ok(rc) {
            if ctx.is_cancelled() {
                break;
            }
            return Err(stmt.error("reading rows"));
        }
        let n = (*fetched).min(rows);
        for r in 0..n {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            for (i, c) in cols.iter().enumerate() {
                reader.cell(&mut w, c, i, r, block)?;
            }
            if !w.end_row() {
                if w.is_full() {
                    more = r + 1 < n || {
                        // SAFETY: as above.
                        let rc = unsafe { (stmt.api.SQLFetch)(stmt.h) };
                        ok(rc) && *fetched > 0
                    };
                }
                break 'fetch;
            }
        }
    }
    let stopped = w.is_full() && more;
    w.finish(more);
    drop(unbind);
    drop(fetched);
    Ok(stopped)
}

/// Unbinds the columns and the fetched-rows pointer when the buffers go away.
struct Unbind<'a>(&'a Stmt);

impl Drop for Unbind<'_> {
    fn drop(&mut self) {
        let s = self.0;
        // SAFETY: a valid statement; removes every pointer into our buffers.
        unsafe {
            (s.api.SQLFreeStmt)(s.h, ffi::SQL_UNBIND);
            (s.api.SQLSetStmtAttrW)(s.h, ffi::SQL_ATTR_ROWS_FETCHED_PTR, std::ptr::null_mut(), 0);
        }
    }
}

struct Reader<'a> {
    stmt: &'a Stmt,
    w: Wide,
    s: String,
    bytes: Vec<u8>,
    scratch: Buf,
    warned: bool,
    caps: Caps,
}

impl Reader<'_> {
    #[inline]
    fn cell(&mut self, w: &mut RowWriter, c: &Col, i: usize, r: usize, block: bool) -> anyhow::Result<()> {
        let b = w.col(i);
        if !c.bound {
            return self.get_data(b, c.plan, (i + 1) as u16);
        }
        let ind = c.ind[r];
        if ind == ffi::SQL_NULL_DATA {
            b.push_null();
            return Ok(());
        }
        let at = r * c.elem;
        let data = &c.data.bytes()[at..at + c.elem];
        match c.plan {
            Plan::I64 => b.push_i64(i64::from_ne_bytes(data[..8].try_into().unwrap())),
            Plan::U64 => b.push_u64(u64::from_ne_bytes(data[..8].try_into().unwrap())),
            Plan::F64 => b.push_f64(f64::from_ne_bytes(data[..8].try_into().unwrap())),
            Plan::F32 => b.push_f64(f32_to_f64(f32::from_ne_bytes(data[..4].try_into().unwrap()))),
            Plan::Bit => b.push_bool(data[0] != 0),
            Plan::WText { .. } => {
                let cap = c.elem - self.w.unit;
                if ind == ffi::SQL_NO_TOTAL || ind as usize > cap {
                    return self.overflow(b, c, i, r, block, cap);
                }
                if self.w.unit == 1 {
                    b.push_text_bytes(&data[..ind as usize]);
                } else {
                    self.s.clear();
                    self.w.decode_into(&data[..ind as usize], &mut self.s);
                    b.push_str(&self.s);
                }
            }
            Plan::AText { decimal, .. } => {
                let cap = c.elem - 1;
                if ind == ffi::SQL_NO_TOTAL || ind as usize > cap {
                    return self.overflow(b, c, i, r, block, cap);
                }
                push_ascii(b, &data[..ind as usize], decimal);
            }
            Plan::Bin { .. } => {
                if ind == ffi::SQL_NO_TOTAL || ind as usize > c.elem {
                    return self.overflow(b, c, i, r, block, c.elem);
                }
                b.push_bytes(&data[..ind as usize]);
            }
        }
        Ok(())
    }

    /// A value longer than its bound buffer: read it whole with `SQLGetData` when the driver allows,
    /// otherwise keep what fitted.
    #[cold]
    fn overflow(
        &mut self,
        b: &mut sag_core::ColumnBuilder,
        c: &Col,
        i: usize,
        r: usize,
        block: bool,
        cap: usize,
    ) -> anyhow::Result<()> {
        let col = (i + 1) as u16;
        if block && self.caps.refetch {
            // SAFETY: positions the cursor on row `r` of the rowset (1-based).
            let rc =
                unsafe { (self.stmt.api.SQLSetPos)(self.stmt.h, r + 1, ffi::SQL_POSITION, ffi::SQL_LOCK_NO_CHANGE) };
            if ok(rc) {
                return self.get_data(b, c.plan, col);
            }
        } else if !block && self.caps.bound_get {
            // One row per fetch: read the bound column again, whole.
            return self.get_data(b, c.plan, col);
        }
        if !self.warned {
            self.warned = true;
            tracing::warn!("odbc: a value in column {col} was longer than the driver declared and was cut");
        }
        let data = &c.data.bytes()[r * c.elem..r * c.elem + cap];
        match c.plan {
            Plan::WText { .. } => {
                self.s.clear();
                self.w.decode_into(&data[..cap - cap % self.w.unit], &mut self.s);
                b.push_str(&self.s);
            }
            Plan::Bin { .. } => b.push_bytes(data),
            _ => push_ascii(b, data, false),
        }
        Ok(())
    }

    /// Reads column `col` of the current row with `SQLGetData`.
    fn get_data(&mut self, b: &mut sag_core::ColumnBuilder, plan: Plan, col: u16) -> anyhow::Result<()> {
        match plan {
            Plan::Bin { .. } => {
                self.bytes.clear();
                if self.stmt.get_bytes_into(col, &mut self.scratch, &mut self.bytes)? {
                    b.push_null();
                } else {
                    b.push_bytes(&self.bytes);
                }
            }
            Plan::WText { .. } | Plan::AText { .. } => {
                self.s.clear();
                if self.stmt.get_text_into(col, &mut self.scratch, &mut self.s)? {
                    b.push_null();
                } else if let Plan::AText { decimal: true, .. } = plan {
                    push_ascii(b, self.s.as_bytes(), true);
                } else {
                    b.push_str(&self.s);
                }
            }
            fixed => {
                let mut v = [0u64; 1];
                let mut ind: Len = 0;
                // SAFETY: an 8-byte buffer for a fixed-size C type.
                let rc = unsafe {
                    (self.stmt.api.SQLGetData)(self.stmt.h, col, fixed.c_type(1), v.as_mut_ptr().cast(), 8, &mut ind)
                };
                self.stmt.check(rc, "reading a value")?;
                let bytes = v[0].to_ne_bytes();
                if ind == ffi::SQL_NULL_DATA {
                    b.push_null();
                } else {
                    match fixed {
                        Plan::I64 => b.push_i64(i64::from_ne_bytes(bytes)),
                        Plan::U64 => b.push_u64(u64::from_ne_bytes(bytes)),
                        Plan::F64 => b.push_f64(f64::from_ne_bytes(bytes)),
                        Plan::F32 => b.push_f64(f32_to_f64(f32::from_ne_bytes(bytes[..4].try_into().unwrap()))),
                        _ => b.push_bool(bytes[0] != 0),
                    }
                }
            }
        }
        Ok(())
    }
}

/// ASCII text from `SQL_C_CHAR`; decimals get a leading zero where drivers drop it (`.5` → `0.5`).
fn push_ascii(b: &mut sag_core::ColumnBuilder, data: &[u8], decimal: bool) {
    let s = match std::str::from_utf8(data) {
        Ok(s) => s,
        Err(_) => {
            b.push_str(&String::from_utf8_lossy(data));
            return;
        }
    };
    if decimal {
        if let Some(rest) = s.strip_prefix('.') {
            let mut t = String::with_capacity(s.len() + 1);
            t.push('0');
            t.push('.');
            t.push_str(rest);
            return b.push_str(&t);
        }
        if let Some(rest) = s.strip_prefix("-.") {
            let mut t = String::with_capacity(s.len() + 1);
            t.push_str("-0.");
            t.push_str(rest);
            return b.push_str(&t);
        }
    }
    b.push_str(s);
}

/// The f64 closest to the f32's shortest decimal form: `0.1f32` reads as `0.1`, not `0.10000000149`.
pub(crate) fn f32_to_f64(v: f32) -> f64 {
    if !v.is_finite() {
        return v as f64;
    }
    let mut buf = [0u8; 32];
    use std::io::Write as _;
    let mut cur = std::io::Cursor::new(&mut buf[..]);
    let _ = write!(cur, "{v}");
    let n = cur.position() as usize;
    std::str::from_utf8(&buf[..n]).ok().and_then(|s| s.parse().ok()).unwrap_or(v as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_and_read_only() {
        assert_eq!(first_keyword("  -- c\n /* x */ select 1"), "SELECT");
        assert!(read_only_allows("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(!read_only_allows("delete from t"));
        assert!(!read_only_allows("/* hi */ INSERT INTO t VALUES (1)"));
    }

    #[test]
    fn floats_keep_their_short_form() {
        assert_eq!(f32_to_f64(0.1), 0.1);
        assert_eq!(f32_to_f64(-3.25), -3.25);
        assert!(f32_to_f64(f32::NAN).is_nan());
    }

    #[test]
    fn plans_and_kinds() {
        let d = |t, size, name: &str| Described {
            name: "c".into(),
            sql_type: t,
            size,
            type_name: name.into(),
            unsigned: false,
        };
        assert_eq!(plan(&d(ffi::SQL_INTEGER, 10, "int"), 2), Plan::I64);
        assert_eq!(plan(&d(ffi::SQL_VARCHAR, 10, "varchar"), 2), Plan::WText { units: 21, long: false });
        assert_eq!(plan(&d(ffi::SQL_VARCHAR, 10, "varchar"), 4), Plan::WText { units: 11, long: false });
        assert!(plan(&d(ffi::SQL_VARCHAR, 0, "text"), 2).long());
        assert!(plan(&d(ffi::SQL_WLONGVARCHAR, 100, "ntext"), 2).long());
        assert_eq!(plan(&d(ffi::SQL_NUMERIC, 10, "numeric"), 2), Plan::AText { bytes: 24, decimal: true });
        assert_eq!(value_kind(ffi::SQL_WLONGVARCHAR, "jsonb"), ValueKind::Json);
        assert_eq!(value_kind(ffi::SQL_VARCHAR, "uuid"), ValueKind::Uuid);
        assert_eq!(value_kind(ffi::SQL_VARCHAR, "varchar"), ValueKind::Text);
        assert_eq!(value_kind(ffi::SQL_VARCHAR, "DECIMAL(10,2)"), ValueKind::Decimal);
        assert_eq!(value_kind(ffi::SQL_VARCHAR, "nvarchar"), ValueKind::Text);
        assert_eq!(value_kind(ffi::SQL_VARCHAR, "mood"), ValueKind::Text);
        assert_eq!(value_kind(ffi::SQL_UNKNOWN_TYPE, "integer"), ValueKind::Int);
        assert_eq!(value_kind(ffi::SQL_TYPE_TIMESTAMP, "timestamptz"), ValueKind::Timestamp);
    }
}
