//! Environment, connection and statement handles, and diagnostics.

use std::ptr::null_mut;
use std::sync::Arc;

use anyhow::bail;
use sag_core::DbError;

use crate::ffi::{self, Api, Handle, SqlReturn, ok, pick};
use crate::wide::{Buf, WString, Wide};

/// One diagnostic record.
#[derive(Debug, Clone)]
pub(crate) struct Diag {
    pub(crate) state: String,
    pub(crate) message: String,
}

/// The diagnostic records on a handle after a call.
pub(crate) fn diagnostics(api: &Api, w: Wide, htype: i16, h: Handle) -> Vec<Diag> {
    let get_diag = pick!(w, api, SQLGetDiagRec, SQLGetDiagRecW);
    let mut out = Vec::new();
    for rec in 1..=32i16 {
        let mut cap: i16 = 1024;
        loop {
            let mut state = Buf::new(8 * w.unit);
            let mut msg = Buf::new((cap as usize + 1) * w.unit);
            let (mut native, mut len) = (0i32, 0i16);
            // SAFETY: buffers are large enough for the lengths passed (in characters).
            let rc = unsafe { get_diag(htype, h, rec, state.ptr(), &mut native, msg.ptr(), cap, &mut len) };
            if !ok(rc) {
                return out;
            }
            if len >= cap && cap < i16::MAX / 2 {
                cap = len.saturating_add(1);
                continue;
            }
            out.push(Diag {
                state: w.decode_nul(state.bytes(), 5),
                message: w.decode_nul(msg.bytes(), len.max(0) as usize).trim_end().to_string(),
            });
            break;
        }
    }
    out
}

/// Turns the diagnostics on a handle into a [`DbError`] (SQLSTATE as the code).
pub(crate) fn error(api: &Api, w: Wide, htype: i16, h: Handle, what: &str) -> anyhow::Error {
    let diags = diagnostics(api, w, htype, h);
    db_error(&diags, what).into()
}

pub(crate) fn db_error(diags: &[Diag], what: &str) -> DbError {
    let Some(first) = diags.first() else {
        return DbError::new(format!("{what} failed (the driver gave no diagnostics)"));
    };
    let mut e = DbError::new(first.message.clone());
    e.code = Some(first.state.clone());
    let rest: Vec<&str> = diags[1..].iter().map(|d| d.message.as_str()).filter(|m| *m != first.message).collect();
    if !rest.is_empty() {
        e.detail = Some(rest.join("\n"));
    }
    e
}

/// An ODBC environment (ODBC 3 behaviour).
pub(crate) struct Env {
    pub(crate) api: &'static Api,
    pub(crate) h: Handle,
}

// SAFETY: environment handles may be used from any thread; the driver manager serializes access.
unsafe impl Send for Env {}
unsafe impl Sync for Env {}

impl Env {
    pub(crate) fn new() -> anyhow::Result<Arc<Env>> {
        let api = ffi::api()?;
        let mut h: Handle = null_mut();
        // SAFETY: plain handle allocation.
        let rc = unsafe { (api.SQLAllocHandle)(ffi::SQL_HANDLE_ENV, null_mut(), &mut h) };
        if !ok(rc) || h.is_null() {
            bail!("the ODBC driver manager ({}) could not allocate an environment", api.path);
        }
        let env = Env { api, h };
        // SAFETY: integer attribute passed by value.
        let rc = unsafe { (api.SQLSetEnvAttr)(h, ffi::SQL_ATTR_ODBC_VERSION, ffi::SQL_OV_ODBC3 as ffi::Pointer, 0) };
        if !ok(rc) {
            return Err(error(api, env.wide(), ffi::SQL_HANDLE_ENV, h, "setting the ODBC version"));
        }
        Ok(Arc::new(env))
    }

    pub(crate) fn wide(&self) -> Wide {
        Wide { unit: self.api.wchar }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and every connection holds an Arc to this environment.
        unsafe { (self.api.SQLFreeHandle)(ffi::SQL_HANDLE_ENV, self.h) };
    }
}

/// A connected connection handle. Lives on one worker thread.
pub(crate) struct Conn {
    /// Keeps the environment alive as long as the connection.
    _env: Arc<Env>,
    pub(crate) api: &'static Api,
    pub(crate) h: Handle,
    pub(crate) w: Wide,
}

// SAFETY: a connection is used by one thread at a time (its worker); it is only moved there.
unsafe impl Send for Conn {}

impl Conn {
    pub(crate) fn connect(env: &Arc<Env>, conn_str: &str, read_only: bool) -> anyhow::Result<Conn> {
        let api = env.api;
        let mut h: Handle = null_mut();
        // SAFETY: plain handle allocation.
        let rc = unsafe { (api.SQLAllocHandle)(ffi::SQL_HANDLE_DBC, env.h, &mut h) };
        if !ok(rc) || h.is_null() {
            return Err(error(api, env.wide(), ffi::SQL_HANDLE_ENV, env.h, "allocating a connection"));
        }
        let w = env.wide();
        let mut conn = Conn { _env: env.clone(), api, h, w };
        // SAFETY: integer attributes passed by value.
        unsafe {
            (api.SQLSetConnectAttrW)(h, ffi::SQL_ATTR_LOGIN_TIMEOUT, 30usize as ffi::Pointer, ffi::SQL_IS_UINTEGER);
            if read_only {
                // A hint: drivers that support it refuse writes.
                (api.SQLSetConnectAttrW)(h, ffi::SQL_ATTR_ACCESS_MODE, ffi::SQL_MODE_READ_ONLY as ffi::Pointer, 0);
            }
        }
        let mut s = w.encode(conn_str);
        let mut out_len = 0i16;
        // SAFETY: the input string is NUL-terminated; no output buffer is requested.
        let rc = unsafe {
            (api.SQLDriverConnectW)(
                h,
                null_mut(),
                s.ptr(),
                ffi::SQL_NTS as i16,
                null_mut(),
                0,
                &mut out_len,
                ffi::SQL_DRIVER_NOPROMPT,
            )
        };
        if !ok(rc) {
            let e = error(api, w, ffi::SQL_HANDLE_DBC, h, "connecting");
            // Not connected: free without SQLDisconnect.
            // SAFETY: the handle is ours.
            unsafe { (api.SQLFreeHandle)(ffi::SQL_HANDLE_DBC, conn.h) };
            conn.h = null_mut();
            return Err(e);
        }
        let forced = std::env::var("SAG_ODBC_TEXT").unwrap_or_default();
        if forced == "narrow" || (forced != "wide" && !cfg!(windows) && !conn.wide_round_trips()) {
            // A driver without wide functions: the driver manager would narrow our UTF-16 to Latin-1.
            // Talk to it through the narrow functions in UTF-8 instead.
            conn.w = Wide { unit: 1 };
        }
        Ok(conn)
    }

    /// Whether text outside Latin-1 survives the wide functions (it does not when the driver manager
    /// converts for a narrow-only driver). Asks the driver to echo a statement with `SQLNativeSql`.
    fn wide_round_trips(&self) -> bool {
        let probe = "SELECT '\u{540D}\u{1F600}'";
        let mut input = self.w.encode(probe);
        let cap = 64usize;
        let mut out = Buf::new((cap + 1) * self.w.unit);
        let mut len = 0i32;
        // SAFETY: the output buffer holds `cap + 1` characters.
        let rc =
            unsafe { (self.api.SQLNativeSqlW)(self.h, input.ptr(), ffi::SQL_NTS, out.ptr(), cap as i32, &mut len) };
        if !ok(rc) {
            // No SQLNativeSql: assume a wide driver.
            return true;
        }
        let echoed = self.w.decode_nul(out.bytes(), (len.max(0) as usize).min(cap));
        echoed.contains('\u{540D}') && echoed.contains('\u{1F600}')
    }

    /// Whether text goes through the narrow functions as UTF-8.
    pub(crate) fn narrow(&self) -> bool {
        self.w.unit == 1
    }

    /// A string-valued `SQLGetInfo`.
    pub(crate) fn info_str(&self, info: u16) -> Option<String> {
        let mut cap = 512usize;
        loop {
            let mut buf = Buf::new(cap + 8);
            let mut len = 0i16;
            // SAFETY: the buffer length is passed in bytes.
            let get_info = pick!(self.w, self.api, SQLGetInfo, SQLGetInfoW);
            let rc = unsafe { get_info(self.h, info, buf.ptr(), cap as i16, &mut len) };
            if !ok(rc) {
                return None;
            }
            if len as usize >= cap && cap < 16384 {
                cap = len as usize + 2 * self.w.unit;
                continue;
            }
            let units = (len.max(0) as usize) / self.w.unit;
            return Some(self.w.decode_nul(buf.bytes(), units));
        }
    }

    pub(crate) fn info_u16(&self, info: u16) -> Option<u16> {
        let mut v = 0u16;
        let mut len = 0i16;
        // SAFETY: a 2-byte numeric info value.
        let rc = unsafe { (self.api.SQLGetInfoW)(self.h, info, (&mut v as *mut u16).cast(), 2, &mut len) };
        ok(rc).then_some(v)
    }

    pub(crate) fn info_u32(&self, info: u16) -> Option<u32> {
        let mut v = 0u32;
        let mut len = 0i16;
        // SAFETY: a 4-byte numeric info value.
        let rc = unsafe { (self.api.SQLGetInfoW)(self.h, info, (&mut v as *mut u32).cast(), 4, &mut len) };
        ok(rc).then_some(v)
    }

    pub(crate) fn set_autocommit(&mut self, on: bool) -> anyhow::Result<()> {
        let v = if on { ffi::SQL_AUTOCOMMIT_ON } else { ffi::SQL_AUTOCOMMIT_OFF };
        // SAFETY: integer attribute passed by value.
        let rc = unsafe { (self.api.SQLSetConnectAttrW)(self.h, ffi::SQL_ATTR_AUTOCOMMIT, v as ffi::Pointer, 0) };
        if !ok(rc) {
            return Err(error(self.api, self.w, ffi::SQL_HANDLE_DBC, self.h, "changing autocommit"));
        }
        Ok(())
    }

    pub(crate) fn end_tran(&mut self, commit: bool) -> anyhow::Result<()> {
        let c = if commit { ffi::SQL_COMMIT } else { ffi::SQL_ROLLBACK };
        // SAFETY: a connected handle.
        let rc = unsafe { (self.api.SQLEndTran)(ffi::SQL_HANDLE_DBC, self.h, c) };
        if !ok(rc) {
            return Err(error(
                self.api,
                self.w,
                ffi::SQL_HANDLE_DBC,
                self.h,
                if commit { "commit" } else { "rollback" },
            ));
        }
        Ok(())
    }

    pub(crate) fn stmt(&self) -> anyhow::Result<Stmt> {
        let mut h: Handle = null_mut();
        // SAFETY: plain handle allocation on a connected handle.
        let rc = unsafe { (self.api.SQLAllocHandle)(ffi::SQL_HANDLE_STMT, self.h, &mut h) };
        if !ok(rc) || h.is_null() {
            return Err(error(self.api, self.w, ffi::SQL_HANDLE_DBC, self.h, "allocating a statement"));
        }
        Ok(Stmt { api: self.api, h, w: self.w })
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if self.h.is_null() {
            return;
        }
        // SAFETY: the handle is ours; statements are freed before (they never outlive a job).
        unsafe {
            (self.api.SQLEndTran)(ffi::SQL_HANDLE_DBC, self.h, ffi::SQL_ROLLBACK);
            (self.api.SQLDisconnect)(self.h);
            (self.api.SQLFreeHandle)(ffi::SQL_HANDLE_DBC, self.h);
        }
    }
}

/// A statement handle, freed on drop.
pub(crate) struct Stmt {
    pub(crate) api: &'static Api,
    pub(crate) h: Handle,
    pub(crate) w: Wide,
}

/// An optional string argument for the catalog functions: `None` is a NULL pointer.
pub(crate) struct Arg(Option<WString>);

impl Arg {
    pub(crate) fn new(w: Wide, s: Option<&str>) -> Arg {
        Arg(s.map(|s| w.encode(s)))
    }

    pub(crate) fn ptr(&mut self) -> *mut std::ffi::c_void {
        self.0.as_mut().map_or(null_mut(), |s| s.ptr())
    }

    pub(crate) fn len(&self) -> i16 {
        if self.0.is_some() { ffi::SQL_NTS as i16 } else { 0 }
    }
}

impl Stmt {
    pub(crate) fn error(&self, what: &str) -> anyhow::Error {
        error(self.api, self.w, ffi::SQL_HANDLE_STMT, self.h, what)
    }

    pub(crate) fn diagnostics(&self) -> Vec<Diag> {
        diagnostics(self.api, self.w, ffi::SQL_HANDLE_STMT, self.h)
    }

    /// The C type text is read as: `SQL_C_WCHAR`, or `SQL_C_CHAR` (UTF-8) for narrow drivers.
    pub(crate) fn text_c_type(&self) -> i16 {
        if self.w.unit == 1 { ffi::SQL_C_CHAR } else { ffi::SQL_C_WCHAR }
    }

    /// Fails on `SQL_ERROR` and friends; `SQL_NO_DATA` and `SQL_SUCCESS_WITH_INFO` pass.
    pub(crate) fn check(&self, rc: SqlReturn, what: &str) -> anyhow::Result<SqlReturn> {
        match rc {
            ffi::SQL_SUCCESS | ffi::SQL_SUCCESS_WITH_INFO | ffi::SQL_NO_DATA => Ok(rc),
            ffi::SQL_INVALID_HANDLE => bail!("{what}: invalid handle"),
            ffi::SQL_NEED_DATA => bail!("{what}: the driver asked for data at execution, which is not supported"),
            _ => Err(self.error(what)),
        }
    }

    pub(crate) fn exec_direct(&self, sql: &str) -> SqlReturn {
        let mut s = self.w.encode(sql);
        let exec = pick!(self.w, self.api, SQLExecDirect, SQLExecDirectW);
        // SAFETY: NUL-terminated statement text.
        unsafe { exec(self.h, s.ptr(), ffi::SQL_NTS) }
    }

    pub(crate) fn num_cols(&self) -> anyhow::Result<usize> {
        let mut n = 0i16;
        // SAFETY: out parameter.
        let rc = unsafe { (self.api.SQLNumResultCols)(self.h, &mut n) };
        self.check(rc, "counting result columns")?;
        Ok(n.max(0) as usize)
    }

    /// Rows affected by the last statement, `None` when unknown.
    pub(crate) fn row_count(&self) -> Option<u64> {
        let mut n: ffi::Len = -1;
        // SAFETY: out parameter.
        let rc = unsafe { (self.api.SQLRowCount)(self.h, &mut n) };
        (ok(rc) && n >= 0).then_some(n as u64)
    }

    pub(crate) fn more_results(&self) -> SqlReturn {
        // SAFETY: a valid statement.
        unsafe { (self.api.SQLMoreResults)(self.h) }
    }

    pub(crate) fn set_attr_usize(&self, attr: i32, v: usize) -> SqlReturn {
        // SAFETY: integer attribute passed by value.
        unsafe { (self.api.SQLSetStmtAttrW)(self.h, attr, v as ffi::Pointer, 0) }
    }

    pub(crate) fn set_attr_ptr(&self, attr: i32, p: ffi::Pointer) -> SqlReturn {
        // SAFETY: the caller keeps `p` valid while the statement uses it.
        unsafe { (self.api.SQLSetStmtAttrW)(self.h, attr, p, 0) }
    }

    /// Reads every remaining row of the current result as text (for catalog functions).
    pub(crate) fn text_rows(&self) -> anyhow::Result<Vec<Vec<Option<String>>>> {
        let n = self.num_cols()?;
        let mut rows = Vec::new();
        let mut buf = Buf::new(1024);
        loop {
            // SAFETY: a valid statement with an open cursor.
            let rc = unsafe { (self.api.SQLFetch)(self.h) };
            if rc == ffi::SQL_NO_DATA {
                break;
            }
            self.check(rc, "reading catalog rows")?;
            let mut row = Vec::with_capacity(n);
            for c in 1..=n {
                row.push(self.get_text(c as u16, &mut buf)?);
            }
            rows.push(row);
        }
        Ok(rows)
    }

    /// `SQLGetData` of one column as text, in pieces as long as needed.
    pub(crate) fn get_text(&self, col: u16, buf: &mut Buf) -> anyhow::Result<Option<String>> {
        let mut out = String::new();
        self.get_text_into(col, buf, &mut out).map(|null| (!null).then_some(out))
    }

    /// Appends column `col` of the current row to `out`; returns whether it was NULL.
    pub(crate) fn get_text_into(&self, col: u16, buf: &mut Buf, out: &mut String) -> anyhow::Result<bool> {
        let unit = self.w.unit;
        loop {
            let mut ind: ffi::Len = 0;
            // SAFETY: `buf` holds `buf.len()` bytes.
            let rc = unsafe {
                (self.api.SQLGetData)(self.h, col, self.text_c_type(), buf.ptr(), buf.len() as ffi::Len, &mut ind)
            };
            if rc == ffi::SQL_NO_DATA {
                // Everything was read by earlier calls.
                return Ok(false);
            }
            self.check(rc, "reading a value")?;
            if ind == ffi::SQL_NULL_DATA {
                return Ok(true);
            }
            let cap = buf.len() - unit; // room for the terminator
            let got = if ind == ffi::SQL_NO_TOTAL || ind as usize > cap { cap - cap % unit } else { ind as usize };
            self.w.decode_into(&buf.bytes()[..got], out);
            if rc == ffi::SQL_SUCCESS {
                return Ok(false);
            }
            // Truncated: grow for the rest when the driver says how much is left.
            if ind != ffi::SQL_NO_TOTAL && (ind as usize) > cap && buf.len() < (1 << 24) {
                *buf = Buf::new((ind as usize - cap + unit).next_power_of_two().min(1 << 24));
            }
        }
    }

    /// `SQLGetData` of one binary column, in pieces; `None` when NULL.
    pub(crate) fn get_bytes_into(&self, col: u16, buf: &mut Buf, out: &mut Vec<u8>) -> anyhow::Result<bool> {
        loop {
            let mut ind: ffi::Len = 0;
            // SAFETY: `buf` holds `buf.len()` bytes.
            let rc = unsafe {
                (self.api.SQLGetData)(self.h, col, ffi::SQL_C_BINARY, buf.ptr(), buf.len() as ffi::Len, &mut ind)
            };
            if rc == ffi::SQL_NO_DATA {
                return Ok(false);
            }
            self.check(rc, "reading a value")?;
            if ind == ffi::SQL_NULL_DATA {
                return Ok(true);
            }
            let got = if ind == ffi::SQL_NO_TOTAL || ind as usize > buf.len() { buf.len() } else { ind as usize };
            out.extend_from_slice(&buf.bytes()[..got]);
            if rc == ffi::SQL_SUCCESS {
                return Ok(false);
            }
            if ind != ffi::SQL_NO_TOTAL && (ind as usize) > buf.len() && buf.len() < (1 << 24) {
                *buf = Buf::new((ind as usize - buf.len()).next_power_of_two().min(1 << 24));
            }
        }
    }
}

impl Drop for Stmt {
    fn drop(&mut self) {
        // SAFETY: the handle is ours.
        unsafe { (self.api.SQLFreeHandle)(ffi::SQL_HANDLE_STMT, self.h) };
    }
}
