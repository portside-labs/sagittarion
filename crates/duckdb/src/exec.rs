//! The query connection, on DuckDB's C API directly.
//!
//! The `duckdb` crate's `Statement` hides what this needs: whether a statement returned rows, changed
//! rows or nothing (`duckdb_result_return_type`), the logical types behind the Arrow schema (HUGEINT vs
//! DECIMAL(38,0), JSON, TIME WITH TIME ZONE), and the chunk vectors themselves. So the streaming path
//! uses the C API (exported by the crate as `duckdb::ffi`) and the `duckdb` crate is used for metadata.

use std::ffi::{CStr, CString, c_char};
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context as _, anyhow, bail};
use duckdb::arrow::array::StructArray;
use duckdb::arrow::ffi::{FFI_ArrowArray, FFI_ArrowSchema, from_ffi};
use duckdb::ffi;
use parking_lot::Mutex;
use sag_core::{ColumnMeta, DbError, Dialect, ExecContext, ValueKind};

use crate::convert::{Converter, Special, Written};

// ---------------------------------------------------------------------------------------------------------
// Handles
// ---------------------------------------------------------------------------------------------------------

/// An open database (file or in-memory). Closed when the last connection is gone.
pub(crate) struct Database {
    raw: ffi::duckdb_database,
}

// SAFETY: a DuckDB database handle may be used from any thread; connections serialize their own use.
unsafe impl Send for Database {}
unsafe impl Sync for Database {}

impl Database {
    /// Opens `path` (`:memory:` for an in-memory database).
    pub(crate) fn open(path: &str, read_only: bool) -> anyhow::Result<Arc<Database>> {
        let cpath = CString::new(path).context("the path contains a NUL byte")?;
        unsafe {
            let mut cfg: ffi::duckdb_config = null_mut();
            if ffi::duckdb_create_config(&mut cfg) != ffi::DuckDBSuccess {
                bail!("could not create a DuckDB configuration");
            }
            struct Cfg(ffi::duckdb_config);
            impl Drop for Cfg {
                fn drop(&mut self) {
                    unsafe { ffi::duckdb_destroy_config(&mut self.0) };
                }
            }
            let cfg = Cfg(cfg);
            let set = |k: &str, v: &str| -> anyhow::Result<()> {
                let (k, v) = (CString::new(k)?, CString::new(v)?);
                if ffi::duckdb_set_config(cfg.0, k.as_ptr(), v.as_ptr()) != ffi::DuckDBSuccess {
                    bail!("could not set DuckDB option {k:?}");
                }
                Ok(())
            };
            set("custom_user_agent", "sagittarion")?;
            if read_only {
                set("access_mode", "READ_ONLY")?;
            }
            let mut db: ffi::duckdb_database = null_mut();
            let mut err: *mut c_char = null_mut();
            let rc = ffi::duckdb_open_ext(cpath.as_ptr(), &mut db, cfg.0, &mut err);
            if rc != ffi::DuckDBSuccess {
                let msg = if err.is_null() {
                    "could not open the database".to_string()
                } else {
                    let m = CStr::from_ptr(err).to_string_lossy().into_owned();
                    ffi::duckdb_free(err.cast());
                    m
                };
                return Err(DbError::new(msg).into());
            }
            Ok(Arc::new(Database { raw: db }))
        }
    }

    pub(crate) fn raw(&self) -> ffi::duckdb_database {
        self.raw
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        unsafe { ffi::duckdb_close(&mut self.raw) };
    }
}

/// The raw connection pointer, shared with whoever may interrupt it. The lock only orders interrupts
/// against disconnecting; queries use the pointer without it.
pub(crate) struct ConnCell {
    conn: Mutex<ffi::duckdb_connection>,
}

// SAFETY: `duckdb_interrupt` may be called from any thread while a query runs on the connection.
unsafe impl Send for ConnCell {}
unsafe impl Sync for ConnCell {}

impl ConnCell {
    pub(crate) fn interrupt(&self) {
        let c = self.conn.lock();
        if !c.is_null() {
            unsafe { ffi::duckdb_interrupt(*c) };
        }
    }
}

/// The connection queries run on. Lives on its worker thread.
pub(crate) struct ExecConn {
    cell: Arc<ConnCell>,
    _db: Arc<Database>,
}

impl ExecConn {
    pub(crate) fn connect(db: &Arc<Database>) -> anyhow::Result<ExecConn> {
        let mut conn: ffi::duckdb_connection = null_mut();
        if unsafe { ffi::duckdb_connect(db.raw, &mut conn) } != ffi::DuckDBSuccess {
            bail!("could not connect to the DuckDB database");
        }
        Ok(ExecConn { cell: Arc::new(ConnCell { conn: Mutex::new(conn) }), _db: db.clone() })
    }

    pub(crate) fn interrupter(&self) -> Arc<ConnCell> {
        self.cell.clone()
    }

    fn raw(&self) -> ffi::duckdb_connection {
        *self.cell.conn.lock()
    }

    /// Runs one statement to completion, returning the rows it changed (for INSERT/UPDATE/DELETE).
    pub(crate) fn exec_count(&mut self, sql: &str) -> anyhow::Result<Option<u64>> {
        let csql = CString::new(sql)?;
        let mut res = QueryResult(unsafe { std::mem::zeroed() });
        if unsafe { ffi::duckdb_query(self.raw(), csql.as_ptr(), &mut res.0) } != ffi::DuckDBSuccess {
            return Err(result_error(&mut res, sql));
        }
        changed_rows(&mut res, sql)
    }

    /// Runs a small metadata query whose columns are all VARCHAR, returning every row.
    pub(crate) fn query_text(&mut self, sql: &str) -> anyhow::Result<Vec<Vec<Option<String>>>> {
        let csql = CString::new(sql)?;
        let mut res = QueryResult(unsafe { std::mem::zeroed() });
        if unsafe { ffi::duckdb_query(self.raw(), csql.as_ptr(), &mut res.0) } != ffi::DuckDBSuccess {
            return Err(result_error(&mut res, sql));
        }
        let ncols = unsafe { ffi::duckdb_column_count(&mut res.0) };
        for c in 0..ncols {
            if unsafe { ffi::duckdb_column_type(&mut res.0, c) } != ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR {
                bail!("metadata query column {c} is not VARCHAR");
            }
        }
        let mut out = Vec::new();
        while let Some(chunk) = fetch(&mut res, sql)? {
            let n = unsafe { ffi::duckdb_data_chunk_get_size(chunk.0) };
            let cols: Vec<(*mut ffi::duckdb_string_t, *mut u64)> = (0..ncols)
                .map(|c| unsafe {
                    let v = ffi::duckdb_data_chunk_get_vector(chunk.0, c);
                    (ffi::duckdb_vector_get_data(v).cast(), ffi::duckdb_vector_get_validity(v))
                })
                .collect();
            for r in 0..n {
                out.push(
                    cols.iter()
                        .map(|&(data, validity)| unsafe {
                            if !validity.is_null() && !ffi::duckdb_validity_row_is_valid(validity, r) {
                                return None;
                            }
                            let s = data.add(r as usize);
                            let len = ffi::duckdb_string_t_length(*s) as usize;
                            let ptr = ffi::duckdb_string_t_data(s);
                            Some(
                                String::from_utf8_lossy(std::slice::from_raw_parts(ptr.cast::<u8>(), len)).into_owned(),
                            )
                        })
                        .collect(),
                );
            }
        }
        Ok(out)
    }
}

impl Drop for ExecConn {
    fn drop(&mut self) {
        let mut c = self.cell.conn.lock();
        if !c.is_null() {
            unsafe { ffi::duckdb_disconnect(&mut *c) };
            *c = null_mut();
        }
    }
}

struct Extracted(ffi::duckdb_extracted_statements);
impl Drop for Extracted {
    fn drop(&mut self) {
        unsafe { ffi::duckdb_destroy_extracted(&mut self.0) };
    }
}

struct Prepared(ffi::duckdb_prepared_statement);
impl Drop for Prepared {
    fn drop(&mut self) {
        unsafe { ffi::duckdb_destroy_prepare(&mut self.0) };
    }
}

struct QueryResult(ffi::duckdb_result);
impl Drop for QueryResult {
    fn drop(&mut self) {
        unsafe { ffi::duckdb_destroy_result(&mut self.0) };
    }
}

struct Chunk(ffi::duckdb_data_chunk);
impl Drop for Chunk {
    fn drop(&mut self) {
        unsafe { ffi::duckdb_destroy_data_chunk(&mut self.0) };
    }
}

pub(crate) struct LogicalType(pub(crate) ffi::duckdb_logical_type);
impl Drop for LogicalType {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ffi::duckdb_destroy_logical_type(&mut self.0) };
        }
    }
}

struct ArrowOptions(ffi::duckdb_arrow_options);
impl Drop for ArrowOptions {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ffi::duckdb_destroy_arrow_options(&mut self.0) };
        }
    }
}

fn check_error_data(mut ed: ffi::duckdb_error_data) -> anyhow::Result<()> {
    if ed.is_null() {
        return Ok(());
    }
    unsafe {
        let res = if ffi::duckdb_error_data_has_error(ed) {
            let msg = CStr::from_ptr(ffi::duckdb_error_data_message(ed)).to_string_lossy().into_owned();
            let code = error_type_name(ffi::duckdb_error_data_error_type(ed));
            let mut e = DbError::new(msg);
            e.code = code.map(str::to_string);
            Err(e.into())
        } else {
            Ok(())
        };
        ffi::duckdb_destroy_error_data(&mut ed);
        res
    }
}

// ---------------------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------------------

unsafe fn owned_cstr(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { ffi::duckdb_free(p.cast()) };
    Some(s)
}

/// DuckDB's name for a logical type: `INTEGER`, `DECIMAL(18,3)`, `VARCHAR[]`, `STRUCT(a INTEGER)`...
pub(crate) fn type_name(lt: ffi::duckdb_logical_type) -> String {
    unsafe {
        if let Some(alias) = owned_cstr(ffi::duckdb_logical_type_get_alias(lt))
            && !alias.is_empty()
        {
            return alias;
        }
        let id = ffi::duckdb_get_type_id(lt);
        let child = |p: ffi::duckdb_logical_type| {
            let t = LogicalType(p);
            type_name(t.0)
        };
        match id {
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_DECIMAL => {
                format!("DECIMAL({},{})", ffi::duckdb_decimal_width(lt), ffi::duckdb_decimal_scale(lt))
            }
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_LIST => format!("{}[]", child(ffi::duckdb_list_type_child_type(lt))),
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_ARRAY => {
                format!("{}[{}]", child(ffi::duckdb_array_type_child_type(lt)), ffi::duckdb_array_type_array_size(lt))
            }
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_MAP => format!(
                "MAP({}, {})",
                child(ffi::duckdb_map_type_key_type(lt)),
                child(ffi::duckdb_map_type_value_type(lt))
            ),
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_STRUCT | ffi::DUCKDB_TYPE_DUCKDB_TYPE_UNION => {
                let is_struct = id == ffi::DUCKDB_TYPE_DUCKDB_TYPE_STRUCT;
                let n = if is_struct {
                    ffi::duckdb_struct_type_child_count(lt)
                } else {
                    ffi::duckdb_union_type_member_count(lt)
                };
                let parts: Vec<String> = (0..n)
                    .map(|i| {
                        let (name, t) = if is_struct {
                            (ffi::duckdb_struct_type_child_name(lt, i), ffi::duckdb_struct_type_child_type(lt, i))
                        } else {
                            (ffi::duckdb_union_type_member_name(lt, i), ffi::duckdb_union_type_member_type(lt, i))
                        };
                        let name = owned_cstr(name).unwrap_or_default();
                        format!("{} {}", Dialect::DuckDb.ident(&name), child(t))
                    })
                    .collect();
                format!("{}({})", if is_struct { "STRUCT" } else { "UNION" }, parts.join(", "))
            }
            other => base_type_name(other).to_string(),
        }
    }
}

fn base_type_name(id: ffi::DUCKDB_TYPE) -> &'static str {
    match id {
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN => "BOOLEAN",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TINYINT => "TINYINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_SMALLINT => "SMALLINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_INTEGER => "INTEGER",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT => "BIGINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_UTINYINT => "UTINYINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_USMALLINT => "USMALLINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_UINTEGER => "UINTEGER",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_UBIGINT => "UBIGINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_FLOAT => "FLOAT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_DOUBLE => "DOUBLE",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP => "TIMESTAMP",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_DATE => "DATE",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIME => "TIME",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_INTERVAL => "INTERVAL",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_HUGEINT => "HUGEINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_UHUGEINT => "UHUGEINT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR => "VARCHAR",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_BLOB => "BLOB",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_S => "TIMESTAMP_S",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_MS => "TIMESTAMP_MS",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_NS => "TIMESTAMP_NS",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_ENUM => "ENUM",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_UUID => "UUID",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIT => "BIT",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIME_TZ => "TIME WITH TIME ZONE",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_TZ => "TIMESTAMP WITH TIME ZONE",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_TZ_NS => "TIMESTAMP_NS WITH TIME ZONE",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGNUM => "BIGNUM",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_SQLNULL => "NULL",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIME_NS => "TIME_NS",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_GEOMETRY => "GEOMETRY",
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARIANT => "VARIANT",
        _ => "UNKNOWN",
    }
}

/// How the grid treats a DuckDB type.
pub(crate) fn value_kind(lt: ffi::duckdb_logical_type) -> ValueKind {
    unsafe {
        if let Some(alias) = owned_cstr(ffi::duckdb_logical_type_get_alias(lt))
            && alias.eq_ignore_ascii_case("json")
        {
            return ValueKind::Json;
        }
        match ffi::duckdb_get_type_id(lt) {
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN => ValueKind::Bool,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_TINYINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_SMALLINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_INTEGER
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_UTINYINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_USMALLINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_UINTEGER
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_UBIGINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_HUGEINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_UHUGEINT
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGNUM => ValueKind::Int,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_FLOAT | ffi::DUCKDB_TYPE_DUCKDB_TYPE_DOUBLE => ValueKind::Float,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_DECIMAL => ValueKind::Decimal,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_ENUM
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIT => ValueKind::Text,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_BLOB => ValueKind::Binary,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_DATE => ValueKind::Date,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIME
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIME_TZ
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIME_NS => ValueKind::Time,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_S
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_MS
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_NS
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_TZ
            | ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP_TZ_NS => ValueKind::Timestamp,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_INTERVAL => ValueKind::Interval,
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_UUID => ValueKind::Uuid,
            _ => ValueKind::Other,
        }
    }
}

fn special(lt: ffi::duckdb_logical_type) -> Special {
    match unsafe { ffi::duckdb_get_type_id(lt) } {
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_HUGEINT => Special::Huge,
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_UHUGEINT => Special::UHuge,
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIME_TZ => Special::TimeTz,
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIT => Special::Bit,
        ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGNUM => Special::Bignum,
        _ => Special::None,
    }
}

// ---------------------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------------------

pub(crate) fn error_type_name(t: ffi::duckdb_error_type) -> Option<&'static str> {
    Some(match t {
        ffi::duckdb_error_type_DUCKDB_ERROR_OUT_OF_RANGE => "OUT_OF_RANGE",
        ffi::duckdb_error_type_DUCKDB_ERROR_CONVERSION => "CONVERSION",
        ffi::duckdb_error_type_DUCKDB_ERROR_DECIMAL => "DECIMAL",
        ffi::duckdb_error_type_DUCKDB_ERROR_MISMATCH_TYPE => "MISMATCH_TYPE",
        ffi::duckdb_error_type_DUCKDB_ERROR_DIVIDE_BY_ZERO => "DIVIDE_BY_ZERO",
        ffi::duckdb_error_type_DUCKDB_ERROR_INVALID_TYPE => "INVALID_TYPE",
        ffi::duckdb_error_type_DUCKDB_ERROR_SERIALIZATION => "SERIALIZATION",
        ffi::duckdb_error_type_DUCKDB_ERROR_TRANSACTION => "TRANSACTION",
        ffi::duckdb_error_type_DUCKDB_ERROR_NOT_IMPLEMENTED => "NOT_IMPLEMENTED",
        ffi::duckdb_error_type_DUCKDB_ERROR_CATALOG => "CATALOG",
        ffi::duckdb_error_type_DUCKDB_ERROR_PARSER => "PARSER",
        ffi::duckdb_error_type_DUCKDB_ERROR_CONSTRAINT => "CONSTRAINT",
        ffi::duckdb_error_type_DUCKDB_ERROR_SYNTAX => "SYNTAX",
        ffi::duckdb_error_type_DUCKDB_ERROR_BINDER => "BINDER",
        ffi::duckdb_error_type_DUCKDB_ERROR_IO => "IO",
        ffi::duckdb_error_type_DUCKDB_ERROR_INTERRUPT => "INTERRUPT",
        ffi::duckdb_error_type_DUCKDB_ERROR_INVALID_INPUT => "INVALID_INPUT",
        ffi::duckdb_error_type_DUCKDB_ERROR_OUT_OF_MEMORY => "OUT_OF_MEMORY",
        ffi::duckdb_error_type_DUCKDB_ERROR_PERMISSION => "PERMISSION",
        ffi::duckdb_error_type_DUCKDB_ERROR_DEPENDENCY => "DEPENDENCY",
        ffi::duckdb_error_type_DUCKDB_ERROR_HTTP => "HTTP",
        ffi::duckdb_error_type_DUCKDB_ERROR_MISSING_EXTENSION => "MISSING_EXTENSION",
        ffi::duckdb_error_type_DUCKDB_ERROR_SEQUENCE => "SEQUENCE",
        ffi::duckdb_error_type_DUCKDB_ERROR_INTERNAL => "INTERNAL",
        ffi::duckdb_error_type_DUCKDB_ERROR_FATAL => "FATAL",
        _ => return None,
    })
}

/// Builds a [`DbError`], locating the `LINE n: …` / `^` context DuckDB appends to parser and binder
/// errors in `sql` and moving it out of the message.
pub(crate) fn db_error(message: &str, code: Option<&str>, sql: &str) -> DbError {
    let mut e = DbError::new(message.trim_end());
    e.code = code.map(str::to_string).or_else(|| code_from_message(message));
    if let Some((pos, context_start)) = error_position(message, sql) {
        e.position = Some(pos);
        e.message = message[..context_start].trim_end().to_string();
    }
    e
}

/// `"Binder Error: …"` → `BINDER`, for errors that come without a type (prepare errors).
fn code_from_message(message: &str) -> Option<String> {
    let head = message.split_once(": ")?.0;
    let kind = head.strip_suffix(" Error")?;
    if kind.is_empty() || kind.len() > 40 || !kind.chars().all(|c| c.is_ascii_alphabetic() || c == ' ') {
        return None;
    }
    Some(kind.to_ascii_uppercase().replace(' ', "_"))
}

/// The 1-based character position the caret in `message` points at, and where the context starts.
pub(crate) fn error_position(message: &str, sql: &str) -> Option<(usize, usize)> {
    let start = message.find("\nLINE ")? + 1;
    let rest = &message[start..];
    let mut lines = rest.lines();
    let line = lines.next()?;
    let caret_line = lines.next()?;
    let after = line.strip_prefix("LINE ")?;
    let colon = after.find(':')?;
    let line_no: usize = after[..colon].trim().parse().ok()?;
    let prefix_chars = "LINE ".len() + colon + 2; // "LINE n: "
    let shown = after.get(colon + 2..)?;
    let caret = caret_line.chars().position(|c| c == '^')?;
    let col_in_shown = caret.checked_sub(prefix_chars)?;
    let src_line = sql.split('\n').nth(line_no.checked_sub(1)?)?;
    // Long lines are shown as a window with "..." on either side: find the window in the source line.
    let (lead, body) = match shown.strip_prefix("...") {
        Some(b) => (3, b),
        None => (0, shown),
    };
    let (body, cut_end) = match body.strip_suffix("...") {
        Some(b) => (b, true),
        None => (body, false),
    };
    let base_chars = if lead == 0 {
        0
    } else if !cut_end && src_line.trim_end_matches('\r').ends_with(body) {
        // The window runs to the end of the line.
        let line = src_line.trim_end_matches('\r');
        line[..line.len() - body.len()].chars().count()
    } else {
        // The whole window (about 60 characters around the error) is distinctive enough to locate.
        let byte = src_line.find(body)?;
        src_line[..byte].chars().count()
    };
    let col = base_chars + col_in_shown.checked_sub(lead)?;
    if col > src_line.chars().count() {
        return None;
    }
    let before: usize = sql.split('\n').take(line_no - 1).map(|l| l.chars().count() + 1).sum();
    Some((before + col + 1, start))
}

// ---------------------------------------------------------------------------------------------------------
// Running statements
// ---------------------------------------------------------------------------------------------------------

/// Statement types a read-only run may execute.
fn allowed_read_only(t: ffi::duckdb_statement_type) -> bool {
    matches!(
        t,
        ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_SELECT
            | ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_EXPLAIN
            | ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_PRAGMA
            | ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_SET
            | ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_VARIABLE_SET
            | ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_TRANSACTION
            | ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_RELATION
    )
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

impl ExecConn {
    /// Runs `sql` (one statement, or several, each recorded as an outcome), streaming rows into `ctx`.
    pub(crate) fn execute(
        &mut self,
        sql: &str,
        ctx: &ExecContext,
        read_only: bool,
        in_tx: &AtomicBool,
    ) -> anyhow::Result<()> {
        let conn = self.raw();
        if conn.is_null() {
            bail!("the connection is closed");
        }
        let csql = CString::new(sql).map_err(|_| anyhow!("the statement contains a NUL character"))?;
        let mut extracted = Extracted(null_mut());
        let n = unsafe { ffi::duckdb_extract_statements(conn, csql.as_ptr(), &mut extracted.0) };
        if n == 0 {
            let err = unsafe { ffi::duckdb_extract_statements_error(extracted.0) };
            if err.is_null() {
                // Nothing but comments and whitespace.
                return Ok(());
            }
            let msg = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
            return Err(db_error(&msg, Some("PARSER"), sql).into());
        }
        // Statement texts for the outcomes, when the app's splitter agrees with DuckDB's.
        let pieces = sag_core::split::split(sql, Dialect::DuckDb);
        let texts: Vec<&str> =
            if pieces.len() as u64 == n { pieces.iter().map(|p| p.text(sql)).collect() } else { Vec::new() };
        for i in 0..n {
            if ctx.is_cancelled() {
                break;
            }
            let t0 = Instant::now();
            let text = texts.get(i as usize).copied().unwrap_or(sql);
            let mut sctx;
            let ctx = if n > 1 && !texts.is_empty() {
                sctx = ctx.clone();
                sctx.statement = text.to_string();
                &sctx
            } else {
                ctx
            };
            let mut stmt = Prepared(null_mut());
            let rc = unsafe { ffi::duckdb_prepare_extracted_statement(conn, extracted.0, i, &mut stmt.0) };
            if rc != ffi::DuckDBSuccess {
                let err = unsafe { ffi::duckdb_prepare_error(stmt.0) };
                let msg = if err.is_null() {
                    "could not prepare the statement".to_string()
                } else {
                    unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
                };
                return Err(db_error(&msg, None, sql).into());
            }
            let stype = unsafe { ffi::duckdb_prepared_statement_type(stmt.0) };
            if read_only && !allowed_read_only(stype) {
                return Err(DbError::new(format!(
                    "{} is not allowed: this connection (or statement) is read-only",
                    first_keyword(text)
                ))
                .into());
            }
            let mut res = QueryResult(unsafe { std::mem::zeroed() });
            let rc = unsafe { ffi::duckdb_execute_prepared_streaming(stmt.0, &mut res.0) };
            if rc != ffi::DuckDBSuccess {
                if ctx.is_cancelled() {
                    bail!("Cancelled");
                }
                return Err(result_error(&mut res, sql));
            }
            if stype == ffi::duckdb_statement_type_DUCKDB_STATEMENT_TYPE_TRANSACTION {
                match first_keyword(text).as_str() {
                    "BEGIN" | "START" => in_tx.store(true, Ordering::Release),
                    "COMMIT" | "END" | "ROLLBACK" | "ABORT" => in_tx.store(false, Ordering::Release),
                    _ => {}
                }
            }
            match unsafe { ffi::duckdb_result_return_type(res.0) } {
                ffi::duckdb_result_type_DUCKDB_RESULT_TYPE_QUERY_RESULT => stream(&mut res, ctx, sql)?,
                ffi::duckdb_result_type_DUCKDB_RESULT_TYPE_CHANGED_ROWS => {
                    let n = changed_rows(&mut res, sql)?;
                    ctx.done(n, None, t0.elapsed());
                }
                _ => ctx.done(None, None, t0.elapsed()),
            }
        }
        Ok(())
    }
}

fn result_error(res: &mut QueryResult, sql: &str) -> anyhow::Error {
    unsafe {
        let p = ffi::duckdb_result_error(&mut res.0);
        let msg =
            if p.is_null() { "query failed".to_string() } else { CStr::from_ptr(p).to_string_lossy().into_owned() };
        let code = error_type_name(ffi::duckdb_result_error_type(&mut res.0));
        db_error(&msg, code, sql).into()
    }
}

/// The next chunk, `None` at the end. Errors raised while streaming surface here.
fn fetch(res: &mut QueryResult, sql: &str) -> anyhow::Result<Option<Chunk>> {
    let chunk = unsafe { ffi::duckdb_fetch_chunk(res.0) };
    if chunk.is_null() {
        let p = unsafe { ffi::duckdb_result_error(&mut res.0) };
        if !p.is_null() {
            return Err(result_error(res, sql));
        }
        return Ok(None);
    }
    let chunk = Chunk(chunk);
    if unsafe { ffi::duckdb_data_chunk_get_size(chunk.0) } == 0 {
        let p = unsafe { ffi::duckdb_result_error(&mut res.0) };
        if !p.is_null() {
            return Err(result_error(res, sql));
        }
        return Ok(None);
    }
    Ok(Some(chunk))
}

/// The `Count` a CHANGED_ROWS result carries in its first value.
fn changed_rows(res: &mut QueryResult, sql: &str) -> anyhow::Result<Option<u64>> {
    unsafe {
        if ffi::duckdb_column_count(&mut res.0) < 1 {
            return Ok(None);
        }
        let lt = LogicalType(ffi::duckdb_column_logical_type(&mut res.0, 0));
        if ffi::duckdb_get_type_id(lt.0) != ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT {
            return Ok(None);
        }
        let Some(chunk) = fetch(res, sql)? else { return Ok(Some(0)) };
        let v = ffi::duckdb_data_chunk_get_vector(chunk.0, 0);
        let data = ffi::duckdb_vector_get_data(v) as *const i64;
        if data.is_null() {
            return Ok(None);
        }
        Ok(Some((*data).max(0) as u64))
    }
}

/// Streams a query result into `ctx`.
fn stream(res: &mut QueryResult, ctx: &ExecContext, sql: &str) -> anyhow::Result<()> {
    let ncols = unsafe { ffi::duckdb_column_count(&mut res.0) };
    let mut types = Vec::with_capacity(ncols as usize);
    let mut names = Vec::with_capacity(ncols as usize);
    for i in 0..ncols {
        unsafe {
            let p = ffi::duckdb_column_name(&mut res.0, i);
            names.push(if p.is_null() { CString::default() } else { CStr::from_ptr(p).to_owned() });
            types.push(LogicalType(ffi::duckdb_column_logical_type(&mut res.0, i)));
        }
    }
    let metas: Vec<ColumnMeta> = names
        .iter()
        .zip(&types)
        .map(|(n, t)| {
            let name = n.to_string_lossy().into_owned();
            let mut m = ColumnMeta::new(name, type_name(t.0), value_kind(t.0));
            m.hidden = m.name.starts_with("__sag_");
            m
        })
        .collect();
    let specials: Vec<Special> = types.iter().map(|t| special(t.0)).collect();

    let options = ArrowOptions(unsafe { ffi::duckdb_result_get_arrow_options(&mut res.0) });
    if options.0.is_null() {
        bail!("DuckDB did not provide Arrow options for the result");
    }
    let mut schema = FFI_ArrowSchema::empty();
    let mut type_ptrs: Vec<ffi::duckdb_logical_type> = types.iter().map(|t| t.0).collect();
    let mut name_ptrs: Vec<*const c_char> = names.iter().map(|n| n.as_ptr()).collect();
    check_error_data(unsafe {
        ffi::duckdb_to_arrow_schema(
            options.0,
            type_ptrs.as_mut_ptr(),
            name_ptrs.as_mut_ptr(),
            ncols,
            &mut schema as *mut FFI_ArrowSchema as *mut ffi::ArrowSchema,
        )
    })?;

    let mut w = ctx.rows(metas);
    let mut conv = Converter::new(specials.clone());
    let raw_needed = conv.needs_chunk();
    let mut raw: Vec<Option<*const u64>> = vec![None; ncols as usize];
    let mut more = false;
    loop {
        if ctx.is_cancelled() {
            break;
        }
        let chunk = match fetch(res, sql) {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                if ctx.is_cancelled() {
                    break;
                }
                return Err(e);
            }
        };
        let mut arr = FFI_ArrowArray::empty();
        check_error_data(unsafe {
            ffi::duckdb_data_chunk_to_arrow(options.0, chunk.0, &mut arr as *mut FFI_ArrowArray as *mut ffi::ArrowArray)
        })?;
        // SAFETY: DuckDB filled `arr` for `schema`; `from_ffi` takes ownership of the array.
        let data = unsafe { from_ffi(arr, &schema) }.context("reading DuckDB's Arrow data")?;
        let batch = StructArray::from(data);
        if raw_needed {
            for (c, sp) in specials.iter().enumerate() {
                if *sp == Special::TimeTz {
                    let v = unsafe { ffi::duckdb_data_chunk_get_vector(chunk.0, c as u64) };
                    raw[c] = Some(unsafe { ffi::duckdb_vector_get_data(v) } as *const u64);
                }
            }
        }
        match conv.write(&batch, &raw, &mut w) {
            Written::All => {}
            Written::Stopped { rest } => {
                if w.is_full() {
                    // Rows left in this chunk, or another chunk coming, mean the result was truncated.
                    more = rest || matches!(fetch(res, sql), Ok(Some(_)));
                }
                break;
            }
        }
        drop(chunk);
    }
    w.finish(more);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Messages as DuckDB formats them (captured from the DuckDB CLI).
    #[test]
    fn finds_error_positions() {
        let sql = "select 'columns',\n  string_agg(column_name||':'||data_type, ', ') from (select 1 as column_name);";
        let msg = "Binder Error: Referenced column \"data_type\" not found in FROM clause!\nCandidate bindings: \"column_name\"\n\nLINE 2:   string_agg(column_name||':'||data_type, ', ') from (select 1 as column_name);\n                                       ^";
        let (pos, ctx_start) = error_position(msg, sql).unwrap();
        let byte = sql.char_indices().nth(pos - 1).unwrap().0;
        assert!(sql[byte..].starts_with("data_type"), "{}", &sql[byte..]);
        assert!(msg[..ctx_start].ends_with("\"column_name\"\n\n"));
        let e = db_error(msg, Some("BINDER"), sql);
        assert_eq!(
            e.message,
            "Binder Error: Referenced column \"data_type\" not found in FROM clause!\nCandidate bindings: \"column_name\""
        );
        assert_eq!(e.position, Some(pos));
    }

    #[test]
    fn finds_positions_in_windowed_lines() {
        let at = |sql: &str, msg: &str| {
            let pos = error_position(msg, sql).unwrap().0;
            sql.chars().skip(pos - 1).take(4).collect::<String>()
        };
        // Truncated at the end only.
        let sql = format!("select {} frm x;", "a, ".repeat(60));
        let msg = "Binder Error: Referenced column \"a\" was not found because the FROM clause is missing\n\nLINE 1: select a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a...\n               ^";
        assert_eq!(error_position(msg, &sql).unwrap().0, 8);
        // Truncated on both sides, in a repetitive line.
        let sql = format!("select {}nope, {} 1 from (select 1 a, 2 b);", "a, ".repeat(30), "b, ".repeat(30));
        let msg = format!(
            "Binder Error: Referenced column \"nope\" not found in FROM clause!\nCandidate bindings: \"a\"\n\nLINE 1: ...{}, nope, {}b...\n{}^",
            ", a".repeat(20),
            "b, ".repeat(16),
            " ".repeat(73)
        );
        assert_eq!(at(&sql, &msg), "nope");
        // Truncated at the start, running to the end of the line.
        let sql = format!("select {} frm x", "a, ".repeat(60));
        let tail: String = sql.chars().skip(sql.chars().count() - 40).collect();
        let msg =
            format!("Parser Error: syntax error at or near \"x\"\n\nLINE 1: ...{tail}\n{}^", " ".repeat(8 + 3 + 39));
        assert_eq!(error_position(&msg, &sql).unwrap().0, sql.chars().count());
    }

    #[test]
    fn keywords() {
        assert_eq!(first_keyword("  -- c\n /* x */ begin transaction"), "BEGIN");
        assert_eq!(first_keyword("COMMIT"), "COMMIT");
    }
}
