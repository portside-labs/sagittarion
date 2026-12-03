//! The ODBC 3.x API, declared here and resolved from the system driver manager at runtime.
//!
//! Nothing links against ODBC at build time: the app starts without a driver manager installed and
//! only an ODBC connection needs one. String arguments use the wide (`W`) entry points; `SQLWCHAR` is
//! UTF-16 for unixODBC and Windows, and a 4-byte `wchar_t` for iODBC (see [`Api::wchar`]). Drivers that
//! only implement the narrow functions get UTF-8 through the narrow ones instead (see `Wide`), because
//! the driver manager's wide-to-narrow conversion loses everything outside Latin-1.

#![allow(non_snake_case, dead_code)]

/// The narrow or the wide entry point, by the text encoding in use (`unit == 1` is narrow UTF-8).
macro_rules! pick {
    ($w:expr, $api:expr, $narrow:ident, $wide:ident) => {
        if $w.unit == 1 { $api.$narrow } else { $api.$wide }
    };
}
pub(crate) use pick;

use std::ffi::c_void;
use std::sync::OnceLock;

pub type Handle = *mut c_void;
pub type SqlReturn = i16;
pub type Pointer = *mut c_void;
/// `SQLWCHAR *`; its unit size is [`Api::wchar`].
pub type WStr = *mut c_void;
pub type Len = isize;
pub type ULen = usize;

pub const SQL_SUCCESS: SqlReturn = 0;
pub const SQL_SUCCESS_WITH_INFO: SqlReturn = 1;
pub const SQL_STILL_EXECUTING: SqlReturn = 2;
pub const SQL_NEED_DATA: SqlReturn = 99;
pub const SQL_NO_DATA: SqlReturn = 100;
pub const SQL_ERROR: SqlReturn = -1;
pub const SQL_INVALID_HANDLE: SqlReturn = -2;

pub const SQL_HANDLE_ENV: i16 = 1;
pub const SQL_HANDLE_DBC: i16 = 2;
pub const SQL_HANDLE_STMT: i16 = 3;

pub const SQL_NTS: i32 = -3;
pub const SQL_NULL_DATA: Len = -1;
pub const SQL_NO_TOTAL: Len = -4;
pub const SQL_IS_UINTEGER: i32 = -5;
pub const SQL_IS_INTEGER: i32 = -6;

// Environment and connection attributes.
pub const SQL_ATTR_ODBC_VERSION: i32 = 200;
pub const SQL_OV_ODBC3: usize = 3;
pub const SQL_ATTR_ACCESS_MODE: i32 = 101;
pub const SQL_MODE_READ_ONLY: usize = 1;
pub const SQL_ATTR_AUTOCOMMIT: i32 = 102;
pub const SQL_AUTOCOMMIT_OFF: usize = 0;
pub const SQL_AUTOCOMMIT_ON: usize = 1;
pub const SQL_ATTR_LOGIN_TIMEOUT: i32 = 103;
pub const SQL_DRIVER_NOPROMPT: u16 = 0;

// Statement attributes.
pub const SQL_ATTR_ROW_BIND_TYPE: i32 = 5;
pub const SQL_BIND_BY_COLUMN: usize = 0;
pub const SQL_ATTR_ROW_STATUS_PTR: i32 = 25;
pub const SQL_ATTR_ROWS_FETCHED_PTR: i32 = 26;
pub const SQL_ATTR_ROW_ARRAY_SIZE: i32 = 27;

pub const SQL_CLOSE: u16 = 0;
pub const SQL_UNBIND: u16 = 2;
pub const SQL_RESET_PARAMS: u16 = 3;
pub const SQL_COMMIT: i16 = 0;
pub const SQL_ROLLBACK: i16 = 1;
pub const SQL_FETCH_NEXT: u16 = 1;
pub const SQL_FETCH_FIRST: u16 = 2;
pub const SQL_POSITION: u16 = 0;
pub const SQL_LOCK_NO_CHANGE: u16 = 0;
pub const SQL_PARAM_INPUT: i16 = 1;
pub const SQL_INDEX_ALL: u16 = 1;
pub const SQL_QUICK: u16 = 0;

// C data types.
pub const SQL_C_CHAR: i16 = 1;
pub const SQL_C_WCHAR: i16 = -8;
pub const SQL_C_SBIGINT: i16 = -25;
pub const SQL_C_UBIGINT: i16 = -27;
pub const SQL_C_DOUBLE: i16 = 8;
pub const SQL_C_FLOAT: i16 = 7;
pub const SQL_C_BIT: i16 = -7;
pub const SQL_C_BINARY: i16 = -2;

// SQL data types.
pub const SQL_UNKNOWN_TYPE: i16 = 0;
pub const SQL_CHAR: i16 = 1;
pub const SQL_NUMERIC: i16 = 2;
pub const SQL_DECIMAL: i16 = 3;
pub const SQL_INTEGER: i16 = 4;
pub const SQL_SMALLINT: i16 = 5;
pub const SQL_FLOAT: i16 = 6;
pub const SQL_REAL: i16 = 7;
pub const SQL_DOUBLE: i16 = 8;
pub const SQL_DATETIME: i16 = 9;
pub const SQL_TIME: i16 = 10;
pub const SQL_TIMESTAMP: i16 = 11;
pub const SQL_VARCHAR: i16 = 12;
pub const SQL_TYPE_DATE: i16 = 91;
pub const SQL_TYPE_TIME: i16 = 92;
pub const SQL_TYPE_TIMESTAMP: i16 = 93;
pub const SQL_TYPE_TIME_WITH_TIMEZONE: i16 = 94;
pub const SQL_TYPE_TIMESTAMP_WITH_TIMEZONE: i16 = 95;
pub const SQL_LONGVARCHAR: i16 = -1;
pub const SQL_BINARY: i16 = -2;
pub const SQL_VARBINARY: i16 = -3;
pub const SQL_LONGVARBINARY: i16 = -4;
pub const SQL_BIGINT: i16 = -5;
pub const SQL_TINYINT: i16 = -6;
pub const SQL_BIT: i16 = -7;
pub const SQL_WCHAR: i16 = -8;
pub const SQL_WVARCHAR: i16 = -9;
pub const SQL_WLONGVARCHAR: i16 = -10;
pub const SQL_GUID: i16 = -11;
pub const SQL_SS_VARIANT: i16 = -150;
pub const SQL_SS_XML: i16 = -152;
pub const SQL_SS_TIME2: i16 = -154;
pub const SQL_SS_TIMESTAMPOFFSET: i16 = -155;
/// `SQL_INTERVAL_YEAR` .. `SQL_INTERVAL_MINUTE_TO_SECOND`.
pub const SQL_INTERVAL_FIRST: i16 = 101;
pub const SQL_INTERVAL_LAST: i16 = 113;

// Column attributes.
pub const SQL_DESC_UNSIGNED: u16 = 8;
pub const SQL_DESC_TYPE_NAME: u16 = 14;

// SQLGetInfo.
pub const SQL_DATA_SOURCE_NAME: u16 = 2;
pub const SQL_DRIVER_NAME: u16 = 6;
pub const SQL_DRIVER_VER: u16 = 7;
pub const SQL_SERVER_NAME: u16 = 13;
pub const SQL_SEARCH_PATTERN_ESCAPE: u16 = 14;
pub const SQL_DATABASE_NAME: u16 = 16;
pub const SQL_DBMS_NAME: u16 = 17;
pub const SQL_DBMS_VER: u16 = 18;
pub const SQL_DATA_SOURCE_READ_ONLY: u16 = 25;
pub const SQL_IDENTIFIER_QUOTE_CHAR: u16 = 29;
pub const SQL_SCHEMA_TERM: u16 = 39;
pub const SQL_CATALOG_NAME_SEPARATOR: u16 = 41;
pub const SQL_CATALOG_TERM: u16 = 42;
pub const SQL_TXN_CAPABLE: u16 = 46;
pub const SQL_USER_NAME: u16 = 47;
pub const SQL_GETDATA_EXTENSIONS: u16 = 81;
pub const SQL_SCHEMA_USAGE: u16 = 91;
pub const SQL_CATALOG_USAGE: u16 = 92;
pub const SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES1: u16 = 146;
pub const SQL_DRIVER_ODBC_VER: u16 = 77;

pub const SQL_GD_ANY_COLUMN: u32 = 1;
pub const SQL_GD_ANY_ORDER: u32 = 2;
pub const SQL_GD_BLOCK: u32 = 4;
pub const SQL_GD_BOUND: u32 = 8;
pub const SQL_CA1_POS_POSITION: u32 = 0x200;
pub const SQL_TC_NONE: u16 = 0;

macro_rules! api {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        /// The driver manager's entry points.
        pub struct Api {
            _lib: libloading::Library,
            /// The library that was loaded.
            pub path: String,
            /// Bytes per `SQLWCHAR`: 2 (UTF-16) or 4 (iODBC's `wchar_t`, UTF-32).
            pub wchar: usize,
            $(pub $name: unsafe extern "system" fn($($ty),*) -> SqlReturn,)*
        }

        impl Api {
            /// # Safety
            /// `lib` must be an ODBC driver manager exporting these functions with these signatures.
            unsafe fn resolve(lib: libloading::Library, path: String, wchar: usize) -> Result<Api, String> {
                $(
                    let $name = unsafe {
                        *lib.get::<unsafe extern "system" fn($($ty),*) -> SqlReturn>(
                            concat!(stringify!($name), "\0").as_bytes(),
                        )
                        .map_err(|e| format!("{path} does not export {}: {e}", stringify!($name)))?
                    };
                )*
                Ok(Api { _lib: lib, path, wchar, $($name,)* })
            }
        }
    };
}

api! {
    SQLAllocHandle(t: i16, input: Handle, out: *mut Handle);
    SQLFreeHandle(t: i16, h: Handle);
    SQLSetEnvAttr(h: Handle, attr: i32, value: Pointer, len: i32);
    SQLSetConnectAttrW(h: Handle, attr: i32, value: Pointer, len: i32);
    SQLDriverConnectW(h: Handle, hwnd: Handle, in_str: WStr, in_len: i16, out_str: WStr, out_max: i16, out_len: *mut i16, completion: u16);
    SQLDisconnect(h: Handle);
    SQLGetInfoW(h: Handle, info: u16, value: Pointer, buf_len: i16, out_len: *mut i16);
    SQLExecDirectW(h: Handle, sql: WStr, len: i32);
    SQLNumResultCols(h: Handle, n: *mut i16);
    SQLDescribeColW(h: Handle, col: u16, name: WStr, name_max: i16, name_len: *mut i16, data_type: *mut i16, size: *mut ULen, digits: *mut i16, nullable: *mut i16);
    SQLColAttributeW(h: Handle, col: u16, field: u16, char_attr: Pointer, buf_len: i16, str_len: *mut i16, num_attr: *mut Len);
    SQLSetStmtAttrW(h: Handle, attr: i32, value: Pointer, len: i32);
    SQLBindCol(h: Handle, col: u16, c_type: i16, value: Pointer, buf_len: Len, ind: *mut Len);
    SQLFetch(h: Handle);
    SQLGetData(h: Handle, col: u16, c_type: i16, value: Pointer, buf_len: Len, ind: *mut Len);
    SQLSetPos(h: Handle, row: ULen, op: u16, lock: u16);
    SQLMoreResults(h: Handle);
    SQLRowCount(h: Handle, n: *mut Len);
    SQLGetDiagRecW(t: i16, h: Handle, rec: i16, state: WStr, native: *mut i32, msg: WStr, msg_max: i16, msg_len: *mut i16);
    SQLCancel(h: Handle);
    SQLFreeStmt(h: Handle, option: u16);
    SQLEndTran(t: i16, h: Handle, completion: i16);
    SQLBindParameter(h: Handle, num: u16, io: i16, c_type: i16, sql_type: i16, size: ULen, digits: i16, value: Pointer, buf_len: Len, ind: *mut Len);
    SQLTablesW(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16, types: WStr, types_len: i16);
    SQLColumnsW(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16, column: WStr, column_len: i16);
    SQLPrimaryKeysW(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16);
    SQLStatisticsW(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16, unique: u16, reserved: u16);
    SQLForeignKeysW(h: Handle, pk_cat: WStr, pk_cat_len: i16, pk_schema: WStr, pk_schema_len: i16, pk_table: WStr, pk_table_len: i16, fk_cat: WStr, fk_cat_len: i16, fk_schema: WStr, fk_schema_len: i16, fk_table: WStr, fk_table_len: i16);
    SQLProceduresW(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, proc_name: WStr, proc_len: i16);
    SQLNativeSqlW(h: Handle, in_str: WStr, in_len: i32, out_str: WStr, out_max: i32, out_len: *mut i32);
    // The narrow (ANSI) entry points, used with UTF-8 for drivers that only have those (see `Wide`).
    SQLExecDirect(h: Handle, sql: WStr, len: i32);
    SQLGetInfo(h: Handle, info: u16, value: Pointer, buf_len: i16, out_len: *mut i16);
    SQLDescribeCol(h: Handle, col: u16, name: WStr, name_max: i16, name_len: *mut i16, data_type: *mut i16, size: *mut ULen, digits: *mut i16, nullable: *mut i16);
    SQLColAttribute(h: Handle, col: u16, field: u16, char_attr: Pointer, buf_len: i16, str_len: *mut i16, num_attr: *mut Len);
    SQLGetDiagRec(t: i16, h: Handle, rec: i16, state: WStr, native: *mut i32, msg: WStr, msg_max: i16, msg_len: *mut i16);
    SQLTables(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16, types: WStr, types_len: i16);
    SQLColumns(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16, column: WStr, column_len: i16);
    SQLPrimaryKeys(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16);
    SQLStatistics(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, table: WStr, table_len: i16, unique: u16, reserved: u16);
    SQLForeignKeys(h: Handle, pk_cat: WStr, pk_cat_len: i16, pk_schema: WStr, pk_schema_len: i16, pk_table: WStr, pk_table_len: i16, fk_cat: WStr, fk_cat_len: i16, fk_schema: WStr, fk_schema_len: i16, fk_table: WStr, fk_table_len: i16);
    SQLProcedures(h: Handle, cat: WStr, cat_len: i16, schema: WStr, schema_len: i16, proc_name: WStr, proc_len: i16);
    SQLDataSourcesW(h: Handle, direction: u16, name: WStr, name_max: i16, name_len: *mut i16, desc: WStr, desc_max: i16, desc_len: *mut i16);
    SQLDriversW(h: Handle, direction: u16, desc: WStr, desc_max: i16, desc_len: *mut i16, attrs: WStr, attrs_max: i16, attrs_len: *mut i16);
}

/// Environment variable naming a driver manager library to load instead of the usual ones.
pub const LIBRARY_ENV: &str = "SAG_ODBC_LIBRARY";

/// Libraries to try, in order.
pub fn candidates() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var(LIBRARY_ENV)
        && !p.trim().is_empty()
    {
        v.push(p.trim().to_string());
    }
    let names: &[&str] = if cfg!(windows) {
        &["odbc32.dll"]
    } else if cfg!(target_os = "macos") {
        &[
            "/opt/homebrew/lib/libodbc.2.dylib",
            "/usr/local/lib/libodbc.2.dylib",
            "/opt/local/lib/libodbc.2.dylib",
            "libodbc.2.dylib",
            "/opt/homebrew/lib/libiodbc.2.dylib",
            "/usr/local/lib/libiodbc.2.dylib",
            "/usr/local/iODBC/lib/libiodbc.2.dylib",
            "libiodbc.2.dylib",
        ]
    } else {
        &["libodbc.so.2", "libodbc.so.1", "libodbc.so", "libiodbc.so.2", "libiodbc.so"]
    };
    v.extend(names.iter().map(|s| s.to_string()));
    v
}

/// How to get a driver manager on this platform.
pub fn install_hint() -> &'static str {
    if cfg!(windows) {
        "odbc32.dll is part of Windows; check that the system ODBC components are present"
    } else if cfg!(target_os = "macos") {
        "install unixODBC with Homebrew (`brew install unixodbc`), then the ODBC driver for your database"
    } else {
        "install unixODBC (`sudo apt install unixodbc` on Debian/Ubuntu, `sudo dnf install unixODBC` on \
         Fedora/RHEL, `sudo pacman -S unixodbc` on Arch), then the ODBC driver for your database"
    }
}

fn load() -> Result<Api, String> {
    let mut tried = Vec::new();
    for path in candidates() {
        // SAFETY: loading a driver manager runs its initialisers; these are the system's ODBC libraries.
        match unsafe { libloading::Library::new(&path) } {
            Ok(lib) => {
                let wchar = if cfg!(windows) || !path.to_ascii_lowercase().contains("iodbc") { 2 } else { 4 };
                // SAFETY: the library is an ODBC driver manager; the declarations follow the ODBC 3.x headers.
                return unsafe { Api::resolve(lib, path, wchar) };
            }
            Err(e) => tried.push(format!("{path} ({e})")),
        }
    }
    Err(format!(
        "No ODBC driver manager was found: {}. Tried: {}",
        install_hint(),
        tried.iter().map(|t| t.split(" (").next().unwrap_or(t)).collect::<Vec<_>>().join(", ")
    ))
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// The driver manager, loaded on first use.
pub fn api() -> anyhow::Result<&'static Api> {
    API.get_or_init(load).as_ref().map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn ok(rc: SqlReturn) -> bool {
    rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO
}
