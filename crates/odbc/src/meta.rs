//! Metadata through the ODBC catalog functions (`SQLTables`, `SQLColumns`, `SQLPrimaryKeys`,
//! `SQLStatistics`, `SQLForeignKeys`, `SQLProcedures`) and `SQLGetInfo`.

use std::collections::BTreeMap;

use anyhow::bail;
use sag_core::*;

use crate::fetch::{sql_type_name, value_kind};
use crate::ffi::{self, pick};
use crate::handles::{Arg, Conn};

type Rows = Vec<Vec<Option<String>>>;

/// How the data source names things.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Naming {
    /// Schemas inside the current catalog (PostgreSQL, SQL Server, Oracle...). Sidebar schema = schema.
    Schemas,
    /// Catalogs only (MySQL databases). Sidebar schema = catalog.
    Catalogs,
    /// Neither (SQLite, files): one implicit schema, named "".
    Flat,
}

/// Facts about the data source, read once after connecting.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    pub(crate) naming: Naming,
    /// Identifier quote, `None` when the source has none.
    pub(crate) quote: Option<String>,
    pub(crate) escape: Option<String>,
    pub(crate) catalog_sep: String,
    pub(crate) current_catalog: Option<String>,
    pub(crate) user: Option<String>,
    pub(crate) dbms: String,
    pub(crate) dbms_ver: String,
    pub(crate) driver: String,
    pub(crate) driver_ver: String,
    pub(crate) transactions: bool,
    pub(crate) procedures: bool,
    pub(crate) read_only: bool,
}

const SQL_PROCEDURES: u16 = 21;

impl Source {
    pub(crate) fn read(conn: &Conn) -> Source {
        let s = |i| conn.info_str(i).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let schema_usage = conn.info_u32(ffi::SQL_SCHEMA_USAGE).unwrap_or(0);
        let catalog_usage = conn.info_u32(ffi::SQL_CATALOG_USAGE).unwrap_or(0);
        let naming = if schema_usage != 0 {
            Naming::Schemas
        } else if catalog_usage != 0 && s(ffi::SQL_CATALOG_NAME_SEPARATOR).is_some() {
            Naming::Catalogs
        } else {
            Naming::Flat
        };
        Source {
            naming,
            quote: conn.info_str(ffi::SQL_IDENTIFIER_QUOTE_CHAR).filter(|q| !q.trim().is_empty()),
            escape: s(ffi::SQL_SEARCH_PATTERN_ESCAPE),
            catalog_sep: s(ffi::SQL_CATALOG_NAME_SEPARATOR).unwrap_or_else(|| ".".into()),
            current_catalog: s(ffi::SQL_DATABASE_NAME),
            user: s(ffi::SQL_USER_NAME),
            dbms: s(ffi::SQL_DBMS_NAME).unwrap_or_else(|| "ODBC".into()),
            dbms_ver: s(ffi::SQL_DBMS_VER).unwrap_or_default(),
            driver: s(ffi::SQL_DRIVER_NAME).unwrap_or_default(),
            driver_ver: s(ffi::SQL_DRIVER_VER).unwrap_or_default(),
            transactions: conn.info_u16(ffi::SQL_TXN_CAPABLE).is_some_and(|t| t != ffi::SQL_TC_NONE),
            procedures: s(SQL_PROCEDURES).is_some_and(|v| v.eq_ignore_ascii_case("Y")),
            read_only: s(ffi::SQL_DATA_SOURCE_READ_ONLY).is_some_and(|v| v.eq_ignore_ascii_case("Y")),
        }
    }

    /// An identifier, always quoted when the source has a quote character (exact case, any name).
    pub(crate) fn ident(&self, name: &str) -> String {
        match self.quote.as_deref() {
            Some(q) => {
                let close = if q == "[" { "]" } else { q };
                format!("{q}{}{close}", name.replace(close, &format!("{close}{close}")))
            }
            None => name.to_string(),
        }
    }

    /// The table's name for SQL: `schema.table`, `catalog.table` or `table`.
    pub(crate) fn qualified(&self, t: &TableRef) -> String {
        let (cat, sch) = self.place(t.schema.as_deref(), t.catalog.as_deref());
        let mut s = String::new();
        if let Some(c) = cat.filter(|c| !c.is_empty()) {
            s.push_str(&self.ident(&c));
            s.push_str(&self.catalog_sep);
        }
        if let Some(sc) = sch.filter(|s| !s.is_empty()) {
            s.push_str(&self.ident(&sc));
            s.push('.');
        }
        s.push_str(&self.ident(&t.name));
        s
    }

    /// The catalog and schema arguments for a sidebar schema name.
    pub(crate) fn place(&self, schema: Option<&str>, catalog: Option<&str>) -> (Option<String>, Option<String>) {
        let schema = schema.filter(|s| !s.is_empty()).map(str::to_string);
        let catalog = catalog.filter(|s| !s.is_empty()).map(str::to_string);
        match self.naming {
            Naming::Schemas => (catalog, schema),
            Naming::Catalogs => (schema.or(catalog), None),
            Naming::Flat => (None, None),
        }
    }

    /// A name as a search pattern matching only itself (when the source can escape `_` and `%`).
    fn pattern(&self, name: &str) -> String {
        match self.escape.as_deref() {
            Some(e) => {
                let mut s = String::with_capacity(name.len() + 4);
                for c in name.chars() {
                    if c == '_' || c == '%' || e.starts_with(c) {
                        s.push_str(e);
                    }
                    s.push(c);
                }
                s
            }
            None => name.to_string(),
        }
    }

    /// The sidebar schema of a row from a catalog function.
    fn sidebar_schema(&self, cat: &Option<String>, sch: &Option<String>) -> String {
        match self.naming {
            Naming::Schemas => sch.clone().unwrap_or_default(),
            Naming::Catalogs => cat.clone().unwrap_or_default(),
            Naming::Flat => String::new(),
        }
    }

    fn table_ref(&self, cat: &Option<String>, sch: &Option<String>, name: String) -> TableRef {
        match self.naming {
            Naming::Schemas => TableRef {
                catalog: cat.clone().filter(|c| Some(c) != self.current_catalog.as_ref() && !c.is_empty()),
                schema: sch.clone(),
                name,
            },
            Naming::Catalogs => TableRef { catalog: None, schema: cat.clone(), name },
            Naming::Flat => TableRef { catalog: None, schema: None, name },
        }
    }
}

const SYSTEM_SCHEMAS: &[&str] = &[
    "information_schema",
    "pg_catalog",
    "pg_toast",
    "sys",
    "mysql",
    "performance_schema",
    "guest",
    "db_owner",
    "db_accessadmin",
    "db_securityadmin",
    "db_ddladmin",
    "db_backupoperator",
    "db_datareader",
    "db_datawriter",
    "db_denydatareader",
    "db_denydatawriter",
    "SYSTEM",
    "SYSIBM",
    "SYSCAT",
    "SYSSTAT",
    "SYSFUN",
    "SYSPROC",
    "CTXSYS",
    "MDSYS",
    "XDB",
    "OUTLN",
];

fn is_system(name: &str) -> bool {
    SYSTEM_SCHEMAS.iter().any(|s| s.eq_ignore_ascii_case(name))
        || name.starts_with("pg_temp")
        || name.starts_with("pg_toast")
}

/// What a `TABLE_TYPE` is in the sidebar.
fn table_kind(t: &str) -> Option<ObjectKind> {
    let t = t.to_ascii_uppercase();
    if t.contains("MATERIALIZED") {
        Some(ObjectKind::MaterializedView)
    } else if t.contains("VIEW") {
        Some(ObjectKind::View)
    } else if t.contains("TABLE") {
        Some(ObjectKind::Table)
    } else {
        None
    }
}

fn arg(conn: &Conn, s: Option<&str>) -> Arg {
    Arg::new(conn.w, s)
}

pub(crate) fn tables(
    conn: &Conn,
    cat: Option<&str>,
    sch: Option<&str>,
    table: Option<&str>,
    types: Option<&str>,
) -> anyhow::Result<Rows> {
    let st = conn.stmt()?;
    let (mut a, mut b, mut c, mut d) = (arg(conn, cat), arg(conn, sch), arg(conn, table), arg(conn, types));
    // SAFETY: NUL-terminated arguments or NULL.
    let rc = unsafe {
        (pick!(st.w, st.api, SQLTables, SQLTablesW))(
            st.h,
            a.ptr(),
            a.len(),
            b.ptr(),
            b.len(),
            c.ptr(),
            c.len(),
            d.ptr(),
            d.len(),
        )
    };
    st.check(rc, "listing tables (SQLTables)")?;
    st.text_rows()
}

fn columns(conn: &Conn, cat: Option<&str>, sch: Option<&str>, table: &str) -> anyhow::Result<Rows> {
    let st = conn.stmt()?;
    let (mut a, mut b, mut c, mut d) = (arg(conn, cat), arg(conn, sch), arg(conn, Some(table)), arg(conn, None));
    // SAFETY: as above.
    let rc = unsafe {
        (pick!(st.w, st.api, SQLColumns, SQLColumnsW))(
            st.h,
            a.ptr(),
            a.len(),
            b.ptr(),
            b.len(),
            c.ptr(),
            c.len(),
            d.ptr(),
            d.len(),
        )
    };
    st.check(rc, "listing columns (SQLColumns)")?;
    st.text_rows()
}

fn primary_keys(conn: &Conn, cat: Option<&str>, sch: Option<&str>, table: &str) -> anyhow::Result<Rows> {
    let st = conn.stmt()?;
    let (mut a, mut b, mut c) = (arg(conn, cat), arg(conn, sch), arg(conn, Some(table)));
    // SAFETY: as above.
    let rc = unsafe {
        (pick!(st.w, st.api, SQLPrimaryKeys, SQLPrimaryKeysW))(
            st.h,
            a.ptr(),
            a.len(),
            b.ptr(),
            b.len(),
            c.ptr(),
            c.len(),
        )
    };
    st.check(rc, "reading the primary key (SQLPrimaryKeys)")?;
    st.text_rows()
}

fn statistics(conn: &Conn, cat: Option<&str>, sch: Option<&str>, table: &str) -> anyhow::Result<Rows> {
    let st = conn.stmt()?;
    let (mut a, mut b, mut c) = (arg(conn, cat), arg(conn, sch), arg(conn, Some(table)));
    // SAFETY: as above.
    let rc = unsafe {
        (pick!(st.w, st.api, SQLStatistics, SQLStatisticsW))(
            st.h,
            a.ptr(),
            a.len(),
            b.ptr(),
            b.len(),
            c.ptr(),
            c.len(),
            ffi::SQL_INDEX_ALL,
            ffi::SQL_QUICK,
        )
    };
    st.check(rc, "reading indexes (SQLStatistics)")?;
    st.text_rows()
}

fn foreign_keys(conn: &Conn, cat: Option<&str>, sch: Option<&str>, table: &str) -> anyhow::Result<Rows> {
    let st = conn.stmt()?;
    let (mut a, mut b, mut c) = (arg(conn, None), arg(conn, None), arg(conn, None));
    let (mut d, mut e, mut f) = (arg(conn, cat), arg(conn, sch), arg(conn, Some(table)));
    // SAFETY: as above.
    let rc = unsafe {
        (pick!(st.w, st.api, SQLForeignKeys, SQLForeignKeysW))(
            st.h,
            a.ptr(),
            a.len(),
            b.ptr(),
            b.len(),
            c.ptr(),
            c.len(),
            d.ptr(),
            d.len(),
            e.ptr(),
            e.len(),
            f.ptr(),
            f.len(),
        )
    };
    st.check(rc, "reading foreign keys (SQLForeignKeys)")?;
    st.text_rows()
}

fn procedures(conn: &Conn, cat: Option<&str>, sch: Option<&str>, name: Option<&str>) -> anyhow::Result<Rows> {
    let st = conn.stmt()?;
    let (mut a, mut b, mut c) = (arg(conn, cat), arg(conn, sch), arg(conn, name));
    // SAFETY: as above.
    let rc = unsafe {
        (pick!(st.w, st.api, SQLProcedures, SQLProceduresW))(st.h, a.ptr(), a.len(), b.ptr(), b.len(), c.ptr(), c.len())
    };
    st.check(rc, "listing procedures (SQLProcedures)")?;
    st.text_rows()
}

/// Runs a query on the metadata connection and returns its rows as text.
pub(crate) fn query_text(conn: &Conn, sql: &str) -> anyhow::Result<Rows> {
    let st = conn.stmt()?;
    let rc = st.exec_direct(sql);
    st.check(rc, "running a metadata query")?;
    if rc == ffi::SQL_NO_DATA || st.num_cols()? == 0 {
        return Ok(Vec::new());
    }
    st.text_rows()
}

fn cell(r: &[Option<String>], i: usize) -> Option<String> {
    r.get(i).cloned().flatten()
}

fn num(r: &[Option<String>], i: usize) -> Option<i64> {
    r.get(i).and_then(|v| v.as_deref()).and_then(|v| v.trim().parse::<f64>().ok()).map(|f| f as i64)
}

/// `proc;1` (SQL Server's numbered procedures) → `proc`.
fn proc_name(n: &str) -> String {
    match n.rsplit_once(';') {
        Some((base, num)) if num.chars().all(|c| c.is_ascii_digit()) => base.to_string(),
        _ => n.to_string(),
    }
}

fn proc_kind(r: &[Option<String>]) -> ObjectKind {
    if num(r, 7) == Some(2) { ObjectKind::Function } else { ObjectKind::Procedure }
}

pub(crate) fn object_kinds(src: &Source) -> Vec<ObjectKind> {
    let mut k = vec![ObjectKind::Table, ObjectKind::View];
    if src.procedures {
        k.push(ObjectKind::Function);
        k.push(ObjectKind::Procedure);
    }
    k
}

pub(crate) fn catalog(conn: &Conn, src: &Source) -> anyhow::Result<Catalog> {
    let kinds = object_kinds(src);
    // name -> counts per kind
    let mut counts: BTreeMap<String, BTreeMap<ObjectKind, u64>> = BTreeMap::new();
    let mut names: Vec<String> = Vec::new();
    let add_name = |names: &mut Vec<String>, n: String| {
        if !names.contains(&n) {
            names.push(n);
        }
    };
    match src.naming {
        Naming::Schemas => {
            if let Ok(rows) = tables(conn, Some(""), Some("%"), Some(""), None) {
                for r in rows {
                    if let Some(s) = cell(&r, 1) {
                        add_name(&mut names, s);
                    }
                }
            }
        }
        Naming::Catalogs => {
            if let Ok(rows) = tables(conn, Some("%"), Some(""), Some(""), None) {
                for r in rows {
                    if let Some(c) = cell(&r, 0) {
                        add_name(&mut names, c);
                    }
                }
            }
        }
        Naming::Flat => add_name(&mut names, String::new()),
    }
    // Objects of the current catalog, counted per schema (all catalogs' counts are not cheap).
    for r in tables(conn, None, None, Some("%"), None)? {
        let Some(kind) = cell(&r, 3).as_deref().and_then(table_kind) else { continue };
        let kind = if kind == ObjectKind::MaterializedView { ObjectKind::View } else { kind };
        let name = src.sidebar_schema(&cell(&r, 0), &cell(&r, 1));
        add_name(&mut names, name.clone());
        *counts.entry(name).or_default().entry(kind).or_default() += 1;
    }
    if src.procedures
        && let Ok(rows) = procedures(conn, None, None, Some("%"))
    {
        for r in rows {
            let name = src.sidebar_schema(&cell(&r, 0), &cell(&r, 1));
            add_name(&mut names, name.clone());
            *counts.entry(name).or_default().entry(proc_kind(&r)).or_default() += 1;
        }
    }
    let counted = |n: &str| match src.naming {
        Naming::Catalogs => src.current_catalog.as_deref() == Some(n) || counts.contains_key(n),
        _ => true,
    };
    let mut schemas: Vec<SchemaSummary> = names
        .iter()
        .map(|n| SchemaSummary {
            name: n.clone(),
            counts: kinds
                .iter()
                .map(|k| {
                    (
                        *k,
                        if counted(n) {
                            Some(counts.get(n).and_then(|c| c.get(k)).copied().unwrap_or(0))
                        } else {
                            None
                        },
                    )
                })
                .collect(),
            system: src.naming != Naming::Flat && is_system(n),
        })
        .collect();
    let default_schema = match src.naming {
        Naming::Flat => None,
        Naming::Catalogs => src.current_catalog.clone(),
        Naming::Schemas => {
            let has = |n: &str| names.iter().find(|s| s.eq_ignore_ascii_case(n)).cloned();
            has("public")
                .or_else(|| has("dbo"))
                .or_else(|| src.user.as_deref().and_then(has))
                .or_else(|| names.iter().find(|n| !is_system(n)).cloned())
        }
    };
    // Default first, then the rest by name, system schemas last.
    schemas.sort_by(|a, b| {
        let key = |s: &SchemaSummary| (Some(&s.name) != default_schema.as_ref(), s.system, s.name.to_lowercase());
        key(a).cmp(&key(b))
    });
    Ok(Catalog { schemas, default_schema, flat: src.naming == Naming::Flat })
}

pub(crate) fn list_objects(conn: &Conn, src: &Source, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    let kind = req.kind.unwrap_or(ObjectKind::Table);
    let (cat, sch) = src.place(req.schema.as_deref(), None);
    let filter = req.filter.as_deref().unwrap_or("").to_lowercase();
    let wanted_schema = req.schema.clone().unwrap_or_default();
    let mut out = Vec::new();
    match kind {
        ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView => {
            let pat = sch.as_deref().map(|s| src.pattern(s));
            for r in tables(conn, cat.as_deref(), pat.as_deref(), Some("%"), None)? {
                let Some(k) = cell(&r, 3).as_deref().and_then(table_kind) else { continue };
                let k = if k == ObjectKind::MaterializedView { ObjectKind::View } else { k };
                if k != kind || src.sidebar_schema(&cell(&r, 0), &cell(&r, 1)) != wanted_schema {
                    continue;
                }
                let name = cell(&r, 2).unwrap_or_default();
                if !filter.is_empty() && !name.to_lowercase().contains(&filter) {
                    continue;
                }
                out.push(ObjectSummary {
                    kind: Some(k),
                    schema: req.schema.clone(),
                    name,
                    comment: cell(&r, 4).filter(|c| !c.is_empty()),
                    ..Default::default()
                });
            }
        }
        ObjectKind::Function | ObjectKind::Procedure if src.procedures => {
            let pat = sch.as_deref().map(|s| src.pattern(s));
            for r in procedures(conn, cat.as_deref(), pat.as_deref(), Some("%"))? {
                if proc_kind(&r) != kind || src.sidebar_schema(&cell(&r, 0), &cell(&r, 1)) != wanted_schema {
                    continue;
                }
                let name = proc_name(&cell(&r, 2).unwrap_or_default());
                if !filter.is_empty() && !name.to_lowercase().contains(&filter) {
                    continue;
                }
                if out.iter().any(|o: &ObjectSummary| o.name == name) {
                    continue;
                }
                out.push(ObjectSummary {
                    kind: Some(kind),
                    schema: req.schema.clone(),
                    name,
                    comment: cell(&r, 6).filter(|c| !c.is_empty()),
                    ..Default::default()
                });
            }
        }
        _ => {}
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.name.cmp(&b.name)));
    if let Some(limit) = req.limit {
        out.truncate(limit);
    }
    Ok(out)
}

/// `varchar(20)`, `numeric(10,2)`: the type name with its size where that matters.
fn display_type(type_name: &str, data_type: i16, size: Option<i64>, digits: Option<i64>) -> String {
    if type_name.contains('(') {
        return type_name.to_string();
    }
    match (data_type, size) {
        (
            ffi::SQL_CHAR
            | ffi::SQL_VARCHAR
            | ffi::SQL_WCHAR
            | ffi::SQL_WVARCHAR
            | ffi::SQL_BINARY
            | ffi::SQL_VARBINARY,
            Some(n),
        ) if n > 0 && n < 1_000_000 => {
            format!("{type_name}({n})")
        }
        (ffi::SQL_DECIMAL | ffi::SQL_NUMERIC, Some(n)) if n > 0 && n < 1000 => match digits {
            Some(d) if d > 0 => format!("{type_name}({n},{d})"),
            _ => format!("{type_name}({n})"),
        },
        _ => type_name.to_string(),
    }
}

fn rule(v: Option<i64>) -> Option<String> {
    Some(
        match v? {
            0 => "CASCADE",
            1 => "RESTRICT",
            2 => "SET NULL",
            3 => "NO ACTION",
            4 => "SET DEFAULT",
            _ => return None,
        }
        .to_string(),
    )
}

pub(crate) fn table_details(conn: &Conn, src: &Source, table: &TableRef) -> anyhow::Result<TableDetails> {
    let (cat, sch) = src.place(table.schema.as_deref(), table.catalog.as_deref());
    let (cat, sch) = (cat.as_deref(), sch.as_deref());
    let same = |r: &[Option<String>], name_col: usize| {
        cell(r, name_col).as_deref() == Some(table.name.as_str())
            && sch.is_none_or(|s| cell(r, 1).as_deref() == Some(s))
            && (src.naming != Naming::Catalogs || cat.is_none_or(|c| cell(r, 0).as_deref() == Some(c)))
    };
    let sch_pat = sch.map(|s| src.pattern(s));
    let name_pat = src.pattern(&table.name);

    let found = tables(conn, cat, sch_pat.as_deref(), Some(&name_pat), None)?.into_iter().find(|r| same(r, 2));
    let Some(found) = found else {
        bail!("{} was not found", table.display());
    };
    let ttype = cell(&found, 3).unwrap_or_default();
    let kind = table_kind(&ttype).unwrap_or(ObjectKind::Table);

    // Primary key.
    let mut pk_rows: Vec<(i64, String, Option<String>)> = primary_keys(conn, cat, sch, &table.name)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| same(r, 2))
        .filter_map(|r| Some((num(&r, 4).unwrap_or(0), cell(&r, 3)?, cell(&r, 5))))
        .collect();
    pk_rows.sort_by_key(|r| r.0);
    let primary_key: Vec<String> = pk_rows.iter().map(|r| r.1.clone()).collect();
    let pk_name = pk_rows.first().and_then(|r| r.2.clone());

    // Columns.
    let mut col_rows: Vec<Vec<Option<String>>> =
        columns(conn, cat, sch_pat.as_deref(), &name_pat)?.into_iter().filter(|r| same(r, 2)).collect();
    col_rows.sort_by_key(|r| num(r, 16).unwrap_or(i64::MAX));
    let columns: Vec<ColumnInfo> = col_rows
        .iter()
        .map(|r| {
            let name = cell(r, 3).unwrap_or_default();
            let data_type = num(r, 4).unwrap_or(0) as i16;
            let type_name =
                cell(r, 5).filter(|t| !t.is_empty()).unwrap_or_else(|| sql_type_name(data_type).to_string());
            ColumnInfo {
                kind: value_kind(data_type, &type_name),
                data_type: display_type(&type_name, data_type, num(r, 6), num(r, 8)),
                nullable: num(r, 10) != Some(0),
                default: cell(r, 12).filter(|d| !d.eq_ignore_ascii_case("NULL")),
                pk: primary_key.iter().position(|k| *k == name).map(|i| i as u32 + 1),
                comment: cell(r, 11).filter(|c| !c.is_empty()),
                name,
                extra: None,
                read_only: false,
            }
        })
        .collect();

    // Indexes, and the row count where the driver reports one.
    let mut row_estimate = None;
    let mut indexes: Vec<IndexInfo> = Vec::new();
    let mut idx_rows: Vec<Vec<Option<String>>> =
        statistics(conn, cat, sch, &table.name).unwrap_or_default().into_iter().filter(|r| same(r, 2)).collect();
    idx_rows.sort_by_key(|r| (cell(r, 5), num(r, 7)));
    for r in &idx_rows {
        if num(r, 6) == Some(0) {
            row_estimate = num(r, 10).filter(|n| *n >= 0).map(|n| n as u64);
            continue;
        }
        let Some(name) = cell(r, 5) else { continue };
        let column = cell(r, 8).or_else(|| cell(r, 12)).unwrap_or_default();
        match indexes.iter_mut().find(|i| i.name == name) {
            Some(i) => i.columns.push(column),
            None => indexes.push(IndexInfo {
                unique: num(r, 3) == Some(0),
                primary: false,
                method: match num(r, 6) {
                    Some(1) => Some("clustered".into()),
                    Some(2) => Some("hashed".into()),
                    _ => None,
                },
                definition: None,
                columns: vec![column],
                name,
            }),
        }
    }
    for i in &mut indexes {
        i.primary = pk_name.as_deref() == Some(i.name.as_str())
            || (i.unique && !primary_key.is_empty() && i.columns == primary_key);
    }

    // Foreign keys from this table.
    let mut fk_rows: Vec<Vec<Option<String>>> =
        foreign_keys(conn, cat, sch, &table.name).unwrap_or_default().into_iter().filter(|r| same(r, 6)).collect();
    fk_rows.sort_by_key(|r| (cell(r, 11), cell(r, 2), num(r, 8)));
    let mut foreign_keys: Vec<ForeignKeyInfo> = Vec::new();
    for r in &fk_rows {
        let name = cell(r, 11).unwrap_or_default();
        let seq = num(r, 8).unwrap_or(1);
        let ref_table = src.table_ref(&cell(r, 0), &cell(r, 1), cell(r, 2).unwrap_or_default());
        let new = match foreign_keys.last() {
            Some(last) => last.name != name || last.ref_table != ref_table || seq <= 1,
            None => true,
        };
        if new {
            foreign_keys.push(ForeignKeyInfo {
                name,
                columns: Vec::new(),
                ref_table,
                ref_columns: Vec::new(),
                on_update: rule(num(r, 9)),
                on_delete: rule(num(r, 10)),
            });
        }
        let fk = foreign_keys.last_mut().expect("pushed above");
        fk.columns.push(cell(r, 7).unwrap_or_default());
        fk.ref_columns.push(cell(r, 3).unwrap_or_default());
    }

    let mut extra = Vec::new();
    if !ttype.eq_ignore_ascii_case("TABLE") && !ttype.eq_ignore_ascii_case("VIEW") && !ttype.is_empty() {
        extra.push(("Type".to_string(), ttype.clone()));
    }
    let ddl = if src.dbms.to_ascii_lowercase().contains("sqlite") {
        sqlite_sql(conn, &table.name).ok().flatten()
    } else {
        None
    };
    Ok(TableDetails {
        table: src.table_ref(&cat.map(str::to_string), &sch.map(str::to_string), table.name.clone()),
        kind: Some(kind),
        columns,
        primary_key,
        rowid: None,
        indexes,
        foreign_keys,
        triggers: Vec::new(),
        ddl,
        row_estimate,
        comment: cell(&found, 4).filter(|c| !c.is_empty()),
        extra,
    })
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn sqlite_sql(conn: &Conn, name: &str) -> anyhow::Result<Option<String>> {
    let rows = query_text(conn, &format!("SELECT sql FROM sqlite_master WHERE name = {}", lit(name)))?;
    Ok(rows.into_iter().next().and_then(|r| cell(&r, 0)))
}

/// Source text from `INFORMATION_SCHEMA` (or `sqlite_master`) where the database has it.
pub(crate) fn definition(conn: &Conn, src: &Source, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
    if src.dbms.to_ascii_lowercase().contains("sqlite") {
        return sqlite_sql(conn, &obj.name);
    }
    let (cat, sch) = src.place(obj.schema.as_deref(), None);
    let owner = match src.naming {
        Naming::Schemas => sch,
        Naming::Catalogs => cat,
        Naming::Flat => None,
    };
    let owner_cond = |col: &str| owner.as_deref().map(|o| format!(" AND {col} = {}", lit(o))).unwrap_or_default();
    let sql = match obj.kind {
        Some(ObjectKind::View) => format!(
            "SELECT VIEW_DEFINITION FROM INFORMATION_SCHEMA.VIEWS WHERE TABLE_NAME = {}{}",
            lit(&obj.name),
            owner_cond("TABLE_SCHEMA")
        ),
        Some(ObjectKind::Function | ObjectKind::Procedure) => format!(
            "SELECT ROUTINE_DEFINITION FROM INFORMATION_SCHEMA.ROUTINES WHERE ROUTINE_NAME = {}{}",
            lit(&obj.name),
            owner_cond("ROUTINE_SCHEMA")
        ),
        _ => return Ok(None),
    };
    // Not every database has these views; no definition then.
    Ok(query_text(conn, &sql).ok().and_then(|rows| rows.into_iter().filter_map(|r| cell(&r, 0)).next()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(naming: Naming, quote: Option<&str>) -> Source {
        Source {
            naming,
            quote: quote.map(str::to_string),
            escape: Some("\\".into()),
            catalog_sep: ".".into(),
            current_catalog: Some("db".into()),
            user: None,
            dbms: "X".into(),
            dbms_ver: String::new(),
            driver: String::new(),
            driver_ver: String::new(),
            transactions: true,
            procedures: true,
            read_only: false,
        }
    }

    #[test]
    fn quoting_and_qualifying() {
        let s = src(Naming::Schemas, Some("\""));
        assert_eq!(s.qualified(&TableRef::new(Some("public"), "My \"T\"")), "\"public\".\"My \"\"T\"\"\"");
        let m = src(Naming::Catalogs, Some("`"));
        assert_eq!(m.qualified(&TableRef::new(Some("shop"), "orders")), "`shop`.`orders`");
        let f = src(Naming::Flat, Some("\""));
        assert_eq!(f.qualified(&TableRef::new(Some(""), "t")), "\"t\"");
        let b = src(Naming::Schemas, Some("["));
        assert_eq!(b.ident("a]b"), "[a]]b]");
        assert_eq!(src(Naming::Flat, None).ident("t"), "t");
    }

    #[test]
    fn patterns_escape_wildcards() {
        let s = src(Naming::Schemas, None);
        assert_eq!(s.pattern("my_table%"), "my\\_table\\%");
        assert_eq!(s.pattern("a\\b"), "a\\\\b");
    }

    #[test]
    fn names_and_rules() {
        assert_eq!(proc_name("p;1"), "p");
        assert_eq!(proc_name("a;b"), "a;b");
        assert_eq!(rule(Some(0)).as_deref(), Some("CASCADE"));
        assert_eq!(display_type("varchar", ffi::SQL_VARCHAR, Some(20), None), "varchar(20)");
        assert_eq!(display_type("numeric", ffi::SQL_NUMERIC, Some(10), Some(2)), "numeric(10,2)");
        assert_eq!(display_type("int", ffi::SQL_INTEGER, Some(10), None), "int");
        assert!(is_system("INFORMATION_SCHEMA") && is_system("pg_toast_temp_1") && !is_system("public"));
    }
}
