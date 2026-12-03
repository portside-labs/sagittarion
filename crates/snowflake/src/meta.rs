//! Catalog, object lists and table details.
//!
//! Object counts come from one `INFORMATION_SCHEMA` query (which needs a warehouse); without one, schemas
//! are listed with `SHOW SCHEMAS` and counts are left unknown. Object lists use `SHOW`, which needs no
//! warehouse. When the connection names no database, the catalog lists every schema of the account as
//! `DATABASE.SCHEMA` and every `TableRef`/`ListRequest` schema is split back into its two parts.

use anyhow::{Context, bail};
use sag_core::{
    Catalog, ColumnInfo, Dialect, Driver, ForeignKeyInfo, IndexInfo, ListRequest, ObjectKind, ObjectRef, ObjectSummary,
    SchemaSummary, TableDetails, TableRef, ValueKind,
};
use serde_json::Value as Json;

use crate::SnowflakeDriver;
use crate::sql;

/// A small result read whole, every value as text.
#[derive(Debug, Clone, Default)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

impl Table {
    /// Index of a column, ignoring case (`SHOW` columns are lower case, `SELECT` ones upper case).
    pub fn col(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.eq_ignore_ascii_case(name))
    }

    /// Accessor for named cells of this table's rows.
    pub fn reader(&self) -> Reader<'_> {
        Reader { table: self }
    }
}

#[derive(Clone, Copy)]
pub struct Reader<'t> {
    table: &'t Table,
}

impl<'t> Reader<'t> {
    /// The cell, `None` for null, a missing column or an empty string.
    pub fn get<'r>(&self, row: &'r [Option<String>], name: &str) -> Option<&'r str> {
        let i = self.table.col(name)?;
        row.get(i)?.as_deref().filter(|s| !s.is_empty())
    }

    pub fn u64(&self, row: &[Option<String>], name: &str) -> Option<u64> {
        self.get(row, name)?.trim().parse().ok()
    }

    pub fn flag(&self, row: &[Option<String>], name: &str) -> bool {
        matches!(self.get(row, name).map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("true" | "y" | "yes"))
    }
}

fn cell(v: Json) -> Option<String> {
    match v {
        Json::Null => None,
        Json::String(s) => Some(s),
        other => Some(other.to_string()),
    }
}

/// Rows of a `data` array (strings, nulls; anything else as JSON text).
pub fn rows_from(json: &str) -> anyhow::Result<Vec<Vec<Option<String>>>> {
    let rows: Vec<Vec<Json>> = serde_json::from_str(json).context("unexpected result data from Snowflake")?;
    Ok(rows.into_iter().map(|r| r.into_iter().map(cell).collect()).collect())
}

/// Rows of a result partition: `{"data": [...]}` or a bare array.
pub fn partition_rows(body: &[u8]) -> anyhow::Result<Vec<Vec<Option<String>>>> {
    let text = std::str::from_utf8(body).context("result partition is not UTF-8")?;
    if text.trim_start().starts_with('[') {
        return rows_from(text);
    }
    #[derive(serde::Deserialize)]
    struct Part<'a> {
        #[serde(borrow)]
        data: Option<&'a serde_json::value::RawValue>,
    }
    let p: Part<'_> = serde_json::from_str(text).context("unexpected result partition from Snowflake")?;
    match p.data {
        Some(d) => rows_from(d.get()),
        None => Ok(Vec::new()),
    }
}

/// Splits a `DB.SCHEMA` catalog name back into catalog and schema when no database is configured.
pub fn normalize(t: &TableRef, no_database: bool) -> TableRef {
    let mut t = t.clone();
    if no_database
        && t.catalog.is_none()
        && let Some(s) = &t.schema
        && let Some((db, schema)) = sql::split_qualified(s)
    {
        t.catalog = Some(db);
        t.schema = Some(schema);
    }
    t
}

/// The value kind of an `INFORMATION_SCHEMA` / `DESCRIBE` type name.
pub fn type_kind(type_name: &str) -> ValueKind {
    let t = type_name.trim().to_ascii_uppercase();
    let base = t.split(['(', ' ']).next().unwrap_or("");
    match base {
        "NUMBER" | "DECIMAL" | "NUMERIC" => {
            // NUMBER(38,0) holds integers; no scale given means 0 as well.
            let scale = t
                .split_once('(')
                .and_then(|(_, rest)| rest.trim_end_matches(')').split(',').nth(1).map(str::trim))
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if scale == 0 { ValueKind::Int } else { ValueKind::Decimal }
        }
        "TEXT" | "VARCHAR" | "STRING" | "CHAR" | "CHARACTER" => ValueKind::Text,
        "ARRAY" | "OBJECT" | "VARIANT" | "GEOGRAPHY" | "GEOMETRY" => ValueKind::Json,
        "VECTOR" | "MAP" => ValueKind::Other,
        _ => ValueKind::from_type_name(&t),
    }
}

/// A type name from `INFORMATION_SCHEMA.COLUMNS` parts, written as `DESCRIBE TABLE` writes it.
fn column_type(r: Reader<'_>, row: &[Option<String>]) -> String {
    let dt = r.get(row, "DATA_TYPE").unwrap_or("").to_ascii_uppercase();
    match dt.as_str() {
        "NUMBER" => match (r.u64(row, "NUMERIC_PRECISION"), r.u64(row, "NUMERIC_SCALE")) {
            (Some(p), Some(s)) => format!("NUMBER({p},{s})"),
            _ => dt,
        },
        "TEXT" => match r.u64(row, "CHARACTER_MAXIMUM_LENGTH") {
            Some(l) => format!("VARCHAR({l})"),
            None => "VARCHAR".into(),
        },
        "BINARY" => match r.u64(row, "CHARACTER_MAXIMUM_LENGTH") {
            Some(l) => format!("BINARY({l})"),
            None => dt,
        },
        "TIME" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" => match r.u64(row, "DATETIME_PRECISION") {
            Some(p) => format!("{dt}({p})"),
            None => dt,
        },
        _ => dt,
    }
}

/// `LIKE` pattern matching exactly `name` (case-insensitively; callers compare exactly afterwards).
fn like_exact(name: &str) -> String {
    let mut p = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if matches!(c, '%' | '_' | '\\') {
            p.push('\\');
        }
        p.push(c);
    }
    Dialect::Snowflake.string_literal(&p)
}

fn lit(s: &str) -> String {
    Dialect::Snowflake.string_literal(s)
}

fn kind_label(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::View | ObjectKind::MaterializedView => "VIEW",
        ObjectKind::Function => "FUNCTION",
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::Sequence => "SEQUENCE",
        _ => "TABLE",
    }
}

impl SnowflakeDriver {
    fn no_database(&self) -> bool {
        self.session.lock().database.is_none()
    }

    /// The database and schema a catalog schema name refers to.
    fn scope(&self, schema: Option<&str>) -> anyhow::Result<(String, String)> {
        let s = self.session();
        let schema = schema.map(str::to_string).filter(|x| !x.is_empty());
        match s.database {
            Some(db) => {
                let schema = schema.or(s.schema).context("no schema chosen")?;
                Ok((db, schema))
            }
            None => {
                let schema = schema.context("no schema chosen")?;
                sql::split_qualified(&schema).with_context(|| format!("`{schema}` is not DATABASE.SCHEMA"))
            }
        }
    }

    /// Database, schema and name of a table reference, filling in the session's.
    fn parts(&self, t: &TableRef) -> anyhow::Result<(String, String, String)> {
        let t = self.normalize(t);
        let s = self.session();
        let db = t.catalog.or(s.database).context("no database chosen")?;
        let schema = t.schema.filter(|x| !x.is_empty()).or(s.schema).context("no schema chosen")?;
        Ok((db, schema, t.name))
    }

    pub(crate) async fn catalog_impl(&self) -> anyhow::Result<Catalog> {
        let session = self.session();
        let kinds = self.capabilities().object_kinds;
        let unknown = || kinds.iter().map(|k| (*k, None)).collect::<Vec<_>>();
        let Some(db) = session.database.clone() else {
            let t = self.query("SHOW SCHEMAS IN ACCOUNT").await?;
            let r = t.reader();
            let mut schemas: Vec<SchemaSummary> = t
                .rows
                .iter()
                .filter_map(|row| {
                    let db = r.get(row, "database_name")?;
                    let name = r.get(row, "name")?;
                    Some(SchemaSummary {
                        name: sql::join_qualified(db, name),
                        counts: unknown(),
                        system: name == "INFORMATION_SCHEMA" || db == "SNOWFLAKE",
                    })
                })
                .collect();
            schemas.sort_by(|a, b| a.name.cmp(&b.name));
            return Ok(Catalog { schemas, default_schema: None, flat: false });
        };

        let is = format!("{}.INFORMATION_SCHEMA", sql::fq(&[&db]));
        let counts_sql = format!(
            "SELECT SCHEMA_NAME AS S, 'schema' AS K, 0 AS N FROM {is}.SCHEMATA \
             UNION ALL SELECT TABLE_SCHEMA, CASE TABLE_TYPE WHEN 'VIEW' THEN 'view' WHEN 'MATERIALIZED VIEW' THEN 'mview' \
             ELSE 'table' END, COUNT(*) FROM {is}.TABLES GROUP BY 1, 2 \
             UNION ALL SELECT FUNCTION_SCHEMA, 'function', COUNT(*) FROM {is}.FUNCTIONS GROUP BY 1 \
             UNION ALL SELECT PROCEDURE_SCHEMA, 'procedure', COUNT(*) FROM {is}.PROCEDURES GROUP BY 1 \
             UNION ALL SELECT STAGE_SCHEMA, 'stage', COUNT(*) FROM {is}.STAGES GROUP BY 1 \
             UNION ALL SELECT SEQUENCE_SCHEMA, 'sequence', COUNT(*) FROM {is}.SEQUENCES GROUP BY 1"
        );
        let mut schemas: Vec<SchemaSummary> = Vec::new();
        match self.query(&counts_sql).await {
            Ok(t) => {
                let r = t.reader();
                let index = |schemas: &mut Vec<SchemaSummary>, name: &str| -> usize {
                    if let Some(i) = schemas.iter().position(|s| s.name == name) {
                        return i;
                    }
                    schemas.push(SchemaSummary {
                        name: name.to_string(),
                        counts: kinds.iter().map(|k| (*k, Some(0))).collect(),
                        system: name == "INFORMATION_SCHEMA",
                    });
                    schemas.len() - 1
                };
                for row in &t.rows {
                    let (Some(name), Some(k)) = (r.get(row, "S"), r.get(row, "K")) else { continue };
                    let i = index(&mut schemas, name);
                    let kind = match k {
                        "table" => ObjectKind::Table,
                        "view" => ObjectKind::View,
                        "mview" => ObjectKind::MaterializedView,
                        "function" => ObjectKind::Function,
                        "procedure" => ObjectKind::Procedure,
                        "stage" => ObjectKind::Stage,
                        "sequence" => ObjectKind::Sequence,
                        _ => continue,
                    };
                    let n = r.u64(row, "N").unwrap_or(0);
                    if let Some(c) = schemas[i].counts.iter_mut().find(|(kk, _)| *kk == kind) {
                        c.1 = Some(c.1.unwrap_or(0) + n);
                    }
                }
            }
            Err(e) => {
                tracing::debug!("Snowflake catalog counts unavailable ({e:#}); listing schemas only");
                let t = self.query(&format!("SHOW SCHEMAS IN DATABASE {}", sql::fq(&[&db]))).await?;
                let r = t.reader();
                for row in &t.rows {
                    if let Some(name) = r.get(row, "name") {
                        schemas.push(SchemaSummary {
                            name: name.to_string(),
                            counts: unknown(),
                            system: name == "INFORMATION_SCHEMA",
                        });
                    }
                }
            }
        }
        schemas.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Catalog { schemas, default_schema: session.schema, flat: false })
    }

    pub(crate) async fn list_objects_impl(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        let kind = req.kind.unwrap_or(ObjectKind::Table);
        let (db, schema) = self.scope(req.schema.as_deref())?;
        let target = sql::fq(&[&db, &schema]);
        let show = match kind {
            ObjectKind::Table => format!("SHOW TABLES IN SCHEMA {target}"),
            ObjectKind::View => format!("SHOW VIEWS IN SCHEMA {target}"),
            ObjectKind::MaterializedView => format!("SHOW MATERIALIZED VIEWS IN SCHEMA {target}"),
            ObjectKind::Function => format!("SHOW USER FUNCTIONS IN SCHEMA {target}"),
            ObjectKind::Procedure => format!("SHOW PROCEDURES IN SCHEMA {target}"),
            ObjectKind::Stage => format!("SHOW STAGES IN SCHEMA {target}"),
            ObjectKind::Sequence => format!("SHOW SEQUENCES IN SCHEMA {target}"),
            _ => return Ok(Vec::new()),
        };
        let t = self.query(&show).await?;
        let r = t.reader();
        let filter = req.filter.as_deref().map(str::trim).filter(|f| !f.is_empty()).map(str::to_lowercase);
        let ui_schema = req.schema.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| schema.clone());
        let mut out = Vec::new();
        for row in &t.rows {
            let Some(name) = r.get(row, "name") else { continue };
            if let Some(f) = &filter
                && !name.to_lowercase().contains(f)
            {
                continue;
            }
            let mut o = ObjectSummary::new(kind, Some(&ui_schema), name);
            o.comment = r.get(row, "comment").or_else(|| r.get(row, "description")).map(str::to_string);
            match kind {
                ObjectKind::Table => {
                    o.row_estimate = r.u64(row, "rows");
                    o.detail = r.get(row, "kind").filter(|k| !k.eq_ignore_ascii_case("TABLE")).map(str::to_lowercase);
                    if r.flag(row, "is_dynamic") {
                        o.detail = Some("dynamic".into());
                    } else if r.flag(row, "is_external") {
                        o.detail = Some("external".into());
                    }
                }
                ObjectKind::View => {
                    if r.flag(row, "is_materialized") {
                        continue;
                    }
                    if r.flag(row, "is_secure") {
                        o.detail = Some("secure".into());
                    }
                }
                ObjectKind::MaterializedView => o.row_estimate = r.u64(row, "rows"),
                ObjectKind::Function | ObjectKind::Procedure => {
                    if r.flag(row, "is_builtin") {
                        continue;
                    }
                    o.detail = r.get(row, "arguments").and_then(sql::arg_types);
                }
                ObjectKind::Stage => o.detail = r.get(row, "type").map(str::to_lowercase),
                _ => {}
            }
            out.push(o);
        }
        out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.detail.cmp(&b.detail)));
        if let Some(l) = req.limit {
            out.truncate(l);
        }
        Ok(out)
    }

    async fn columns(&self, db: &str, schema: &str, name: &str, view: bool) -> anyhow::Result<Vec<ColumnInfo>> {
        let q = format!(
            "SELECT COLUMN_NAME, DATA_TYPE, IS_NULLABLE, COLUMN_DEFAULT, CHARACTER_MAXIMUM_LENGTH, NUMERIC_PRECISION, \
             NUMERIC_SCALE, DATETIME_PRECISION, IS_IDENTITY, IDENTITY_START, IDENTITY_INCREMENT, COMMENT \
             FROM {}.INFORMATION_SCHEMA.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
            sql::fq(&[db]),
            lit(schema),
            lit(name)
        );
        match self.query(&q).await {
            Ok(t) if !t.rows.is_empty() => {
                let r = t.reader();
                return Ok(t
                    .rows
                    .iter()
                    .map(|row| {
                        let data_type = column_type(r, row);
                        let identity = r.get(row, "IS_IDENTITY").is_some_and(|v| v.eq_ignore_ascii_case("YES"));
                        ColumnInfo {
                            name: r.get(row, "COLUMN_NAME").unwrap_or_default().to_string(),
                            kind: type_kind(&data_type),
                            data_type,
                            nullable: r.get(row, "IS_NULLABLE").is_none_or(|v| v.eq_ignore_ascii_case("YES")),
                            default: r.get(row, "COLUMN_DEFAULT").map(str::to_string),
                            pk: None,
                            extra: identity.then(|| {
                                match (r.get(row, "IDENTITY_START"), r.get(row, "IDENTITY_INCREMENT")) {
                                    (Some(s), Some(i)) => format!("identity ({s}, {i})"),
                                    _ => "identity".to_string(),
                                }
                            }),
                            read_only: false,
                            comment: r.get(row, "COMMENT").map(str::to_string),
                        }
                    })
                    .collect());
            }
            Ok(_) => {}
            Err(e) => tracing::debug!("INFORMATION_SCHEMA.COLUMNS failed ({e:#}); using DESCRIBE"),
        }
        let what = if view { "VIEW" } else { "TABLE" };
        let t = self.query(&format!("DESCRIBE {what} {}", sql::fq(&[db, schema, name]))).await?;
        let r = t.reader();
        Ok(t.rows
            .iter()
            .filter(|row| r.get(row, "kind").is_none_or(|k| k.eq_ignore_ascii_case("COLUMN")))
            .map(|row| {
                let data_type = r.get(row, "type").unwrap_or_default().to_string();
                let default = r.get(row, "default").map(str::to_string);
                let expression = r.get(row, "expression").map(str::to_string);
                ColumnInfo {
                    name: r.get(row, "name").unwrap_or_default().to_string(),
                    kind: type_kind(&data_type),
                    data_type,
                    nullable: r.get(row, "null?").is_none_or(|v| v.eq_ignore_ascii_case("Y")),
                    extra: default
                        .as_deref()
                        .filter(|d| d.to_ascii_uppercase().starts_with("IDENTITY") || d.contains(".NEXTVAL"))
                        .map(|_| "identity".to_string())
                        .or_else(|| expression.as_ref().map(|_| "virtual".to_string())),
                    read_only: expression.is_some(),
                    default,
                    pk: None,
                    comment: r.get(row, "comment").map(str::to_string),
                }
            })
            .collect())
    }

    /// `SHOW PRIMARY KEYS` / `SHOW UNIQUE KEYS`: constraint name → columns in key order.
    async fn keys(&self, what: &str, target: &str) -> Vec<(String, Vec<String>)> {
        let t = match self.query(&format!("SHOW {what} KEYS IN TABLE {target}")).await {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!("SHOW {what} KEYS failed: {e:#}");
                return Vec::new();
            }
        };
        let r = t.reader();
        let mut parts: Vec<(String, u64, String)> = t
            .rows
            .iter()
            .filter_map(|row| {
                Some((
                    r.get(row, "constraint_name").unwrap_or("").to_string(),
                    r.u64(row, "key_sequence").unwrap_or(0),
                    r.get(row, "column_name")?.to_string(),
                ))
            })
            .collect();
        parts.sort();
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for (c, _, col) in parts {
            match out.last_mut() {
                Some((name, cols)) if *name == c => cols.push(col),
                _ => out.push((c, vec![col])),
            }
        }
        out
    }

    async fn foreign_keys(&self, target: &str, db: &str) -> Vec<ForeignKeyInfo> {
        let t = match self.query(&format!("SHOW IMPORTED KEYS IN TABLE {target}")).await {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!("SHOW IMPORTED KEYS failed: {e:#}");
                return Vec::new();
            }
        };
        let r = t.reader();
        let no_db = self.no_database();
        let mut rows: Vec<&Vec<Option<String>>> = t.rows.iter().collect();
        rows.sort_by_key(|row| {
            (r.get(row, "fk_name").unwrap_or("").to_string(), r.u64(row, "key_sequence").unwrap_or(0))
        });
        let mut out: Vec<ForeignKeyInfo> = Vec::new();
        for row in rows {
            let (Some(col), Some(ref_col), Some(ref_table)) =
                (r.get(row, "fk_column_name"), r.get(row, "pk_column_name"), r.get(row, "pk_table_name"))
            else {
                continue;
            };
            let name = r.get(row, "fk_name").unwrap_or("").to_string();
            if let Some(fk) = out.last_mut()
                && fk.name == name
            {
                fk.columns.push(col.to_string());
                fk.ref_columns.push(ref_col.to_string());
                continue;
            }
            let ref_db = r.get(row, "pk_database_name").unwrap_or(db);
            let ref_schema = r.get(row, "pk_schema_name").unwrap_or("");
            let ref_table = if no_db {
                TableRef::new(Some(&sql::join_qualified(ref_db, ref_schema)), ref_table)
            } else {
                TableRef {
                    catalog: (ref_db != db).then(|| ref_db.to_string()),
                    schema: Some(ref_schema.to_string()),
                    name: ref_table.to_string(),
                }
            };
            let rule = |k: &str| r.get(row, k).map(str::to_string).filter(|v| !v.eq_ignore_ascii_case("NO ACTION"));
            out.push(ForeignKeyInfo {
                name,
                columns: vec![col.to_string()],
                ref_table,
                ref_columns: vec![ref_col.to_string()],
                on_update: rule("update_rule"),
                on_delete: rule("delete_rule"),
            });
        }
        out
    }

    /// `SHOW TABLES|VIEWS LIKE 'name' IN SCHEMA ...`, the row naming exactly `name`.
    async fn show_one(&self, what: &str, target_schema: &str, name: &str) -> Option<(Table, usize)> {
        let t = self.query(&format!("SHOW {what} LIKE {} IN SCHEMA {target_schema}", like_exact(name))).await.ok()?;
        let r = t.reader();
        let i = t.rows.iter().position(|row| r.get(row, "name") == Some(name))?;
        Some((t, i))
    }

    async fn ddl(&self, kind: &str, object: &str) -> Option<String> {
        let t = self.query(&format!("SELECT GET_DDL({}, {}, TRUE)", lit(kind), lit(object))).await.ok()?;
        t.rows.into_iter().next()?.into_iter().next().flatten().filter(|s| !s.trim().is_empty())
    }

    pub(crate) async fn table_details_impl(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        let (db, schema, name) = self.parts(table)?;
        let target_schema = sql::fq(&[&db, &schema]);
        let target = sql::fq(&[&db, &schema, &name]);
        let (tables, views, pks, uks, fks) = futures::join!(
            self.show_one("TABLES", &target_schema, &name),
            self.show_one("VIEWS", &target_schema, &name),
            self.keys("PRIMARY", &target),
            self.keys("UNIQUE", &target),
            self.foreign_keys(&target, &db),
        );
        let mut d = TableDetails { table: table.clone(), ..Default::default() };
        let mut view_text = None;
        if let Some((t, i)) = &tables {
            let r = t.reader();
            let row = &t.rows[*i];
            d.kind = Some(ObjectKind::Table);
            d.row_estimate = r.u64(row, "rows");
            d.comment = r.get(row, "comment").map(str::to_string);
            if let Some(b) = r.u64(row, "bytes") {
                d.extra.push(("Size".into(), sag_core::format::bytes(b)));
            }
            for (label, key) in [
                ("Kind", "kind"),
                ("Owner", "owner"),
                ("Clustering key", "cluster_by"),
                ("Retention (days)", "retention_time"),
                ("Created", "created_on"),
            ] {
                if let Some(v) = r.get(row, key) {
                    d.extra.push((label.into(), v.to_string()));
                }
            }
        } else if let Some((t, i)) = &views {
            let r = t.reader();
            let row = &t.rows[*i];
            d.kind = Some(if r.flag(row, "is_materialized") { ObjectKind::MaterializedView } else { ObjectKind::View });
            d.comment = r.get(row, "comment").map(str::to_string);
            view_text = r.get(row, "text").map(str::to_string);
            if r.flag(row, "is_secure") {
                d.extra.push(("Secure".into(), "yes".into()));
            }
            for (label, key) in [("Owner", "owner"), ("Created", "created_on")] {
                if let Some(v) = r.get(row, key) {
                    d.extra.push((label.into(), v.to_string()));
                }
            }
        }
        let is_view = d.is_view();
        let (columns, ddl) = futures::join!(
            self.columns(&db, &schema, &name, is_view),
            self.ddl(kind_label(d.kind.unwrap_or(ObjectKind::Table)), &target),
        );
        d.columns = match columns {
            Ok(c) => c,
            Err(e) if d.kind.is_none() => return Err(e),
            Err(e) => {
                tracing::debug!("columns of {target} unavailable: {e:#}");
                Vec::new()
            }
        };
        if d.kind.is_none() && d.columns.is_empty() {
            bail!("{} not found, or not visible to the current role", table.display());
        }
        d.kind.get_or_insert(ObjectKind::Table);
        if let Some((cname, cols)) = pks.first() {
            d.primary_key = cols.clone();
            for (pos, c) in cols.iter().enumerate() {
                if let Some(ci) = d.columns.iter_mut().find(|ci| &ci.name == c) {
                    ci.pk = Some(pos as u32 + 1);
                }
            }
            d.indexes.push(IndexInfo {
                name: cname.clone(),
                columns: cols.clone(),
                unique: true,
                primary: true,
                method: None,
                definition: None,
            });
        }
        for (cname, cols) in uks {
            d.indexes.push(IndexInfo { name: cname, columns: cols, unique: true, ..Default::default() });
        }
        d.foreign_keys = fks;
        d.ddl = ddl.or(view_text);
        Ok(d)
    }

    pub(crate) async fn definition_impl(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        let kind = obj.kind.unwrap_or(ObjectKind::Table);
        let (db, schema, name) = self.parts(&TableRef::new(obj.schema.as_deref(), obj.name.clone()))?;
        let mut object = sql::fq(&[&db, &schema, &name]);
        match kind {
            ObjectKind::Function | ObjectKind::Procedure => {
                object.push_str(obj.detail.as_deref().unwrap_or("()"));
            }
            ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView | ObjectKind::Sequence => {}
            _ => return Ok(None),
        }
        let t = self.query(&format!("SELECT GET_DDL({}, {}, TRUE)", lit(kind_label(kind)), lit(&object))).await?;
        Ok(t.rows.into_iter().next().and_then(|r| r.into_iter().next()).flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_of_types() {
        assert_eq!(type_kind("NUMBER(38,0)"), ValueKind::Int);
        assert_eq!(type_kind("NUMBER(10,2)"), ValueKind::Decimal);
        assert_eq!(type_kind("NUMBER"), ValueKind::Int);
        assert_eq!(type_kind("VARCHAR(16777216)"), ValueKind::Text);
        assert_eq!(type_kind("FLOAT"), ValueKind::Float);
        assert_eq!(type_kind("TIMESTAMP_NTZ(9)"), ValueKind::Timestamp);
        assert_eq!(type_kind("ARRAY"), ValueKind::Json);
        assert_eq!(type_kind("BINARY(8388608)"), ValueKind::Binary);
        assert_eq!(type_kind("BOOLEAN"), ValueKind::Bool);
        assert_eq!(type_kind("DATE"), ValueKind::Date);
    }

    #[test]
    fn normalizes_qualified_schemas() {
        let t = TableRef::new(Some("SALES.PUBLIC"), "ORDERS");
        let n = normalize(&t, true);
        assert_eq!((n.catalog.as_deref(), n.schema.as_deref()), (Some("SALES"), Some("PUBLIC")));
        assert_eq!(Dialect::Snowflake.qualified(&n), "SALES.PUBLIC.ORDERS");
        // With a database configured, schema names are taken as they are.
        assert_eq!(normalize(&t, false), t);
        let q = TableRef::new(Some("\"my.db\".PUBLIC"), "t");
        let n = normalize(&q, true);
        assert_eq!(n.catalog.as_deref(), Some("my.db"));
        assert_eq!(Dialect::Snowflake.qualified(&n), "\"my.db\".PUBLIC.\"t\"");
    }

    #[test]
    fn partitions_and_patterns() {
        assert_eq!(partition_rows(br#"[["1",null],["2","x"]]"#).unwrap().len(), 2);
        let rows = partition_rows(br#"{"data":[["1",true,3]]}"#).unwrap();
        assert_eq!(rows[0], vec![Some("1".into()), Some("true".into()), Some("3".into())]);
        assert_eq!(like_exact("MY_T%"), r"'MY\\_T\\%'");
    }
}
