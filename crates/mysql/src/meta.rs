//! Catalog and table metadata from `information_schema` and `SHOW CREATE ...`, read on the metadata pool so
//! it never waits behind a running query. Each call is one multi-statement round trip.

use std::collections::HashMap;

use anyhow::bail;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Row, Value};
use sag_core::{
    Catalog, ColumnInfo, Dialect, ForeignKeyInfo, IndexInfo, ListRequest, ObjectKind, ObjectRef, ObjectSummary,
    SchemaSummary, TableDetails, TableRef, TriggerInfo, format,
};

use crate::{MySqlDriver, error, types};

const SYSTEM_SCHEMAS: [&str; 4] = ["information_schema", "mysql", "performance_schema", "sys"];

/// One result of a multi-statement metadata query, as text.
#[derive(Debug, Default, Clone)]
pub struct TextSet {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

impl TextSet {
    fn col(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.eq_ignore_ascii_case(name))
    }
}

/// Runs `sql` (one or more statements) and reads every result as text. Stops at the first error and
/// returns it with the results read before it.
pub async fn text_sets(conn: &mut Conn, sql: &str) -> (Vec<TextSet>, Option<mysql_async::Error>) {
    let mut out = Vec::new();
    let mut result = match conn.query_iter(sql).await {
        Ok(r) => r,
        Err(e) => return (out, Some(e)),
    };
    loop {
        let columns: Vec<String> =
            result.columns().map(|cols| cols.iter().map(|c| c.name_str().into_owned()).collect()).unwrap_or_default();
        let mut set = TextSet { columns, rows: Vec::new() };
        loop {
            match result.next().await {
                Ok(Some(row)) => set.rows.push(row_strings(&row)),
                Ok(None) => break,
                Err(e) => {
                    out.push(set);
                    return (out, Some(e));
                }
            }
        }
        out.push(set);
        if result.is_empty() {
            // A later statement's failure surfaces on the read after the last result.
            if let Err(e) = result.next().await {
                return (out, Some(e));
            }
            break;
        }
    }
    (out, None)
}

fn row_strings(row: &Row) -> Vec<Option<String>> {
    (0..row.len())
        .map(|i| match row.as_ref(i) {
            None | Some(Value::NULL) => None,
            Some(Value::Bytes(b)) => Some(String::from_utf8_lossy(b).into_owned()),
            Some(v) => Some(v.as_sql(true).trim_matches('\'').to_string()),
        })
        .collect()
}

/// A string literal that reads the same whatever `sql_mode` says about backslashes.
pub fn lit(s: &str) -> String {
    if s.contains(['\\', '\0']) {
        let mut hex = String::with_capacity(s.len() * 2 + 12);
        hex.push_str("_utf8mb4 X'");
        for b in s.bytes() {
            hex.push_str(&format!("{b:02X}"));
        }
        hex.push('\'');
        hex
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

/// `LOWER(col) LIKE '%filter%'`, with LIKE wildcards in the filter taken literally.
fn name_filter(column: &str, filter: Option<&str>) -> String {
    let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) else {
        return String::new();
    };
    let mut pat = String::from("%");
    for ch in f.to_lowercase().chars() {
        if matches!(ch, '!' | '%' | '_') {
            pat.push('!');
        }
        pat.push(ch);
    }
    pat.push('%');
    format!(" AND LOWER({column}) LIKE {} ESCAPE '!'", lit(&pat))
}

/// Runs a metadata query on the pool. A connection the server dropped while idle is replaced once.
/// Results after the first failing statement are missing; that error is returned beside the results.
async fn meta_sets(d: &MySqlDriver, sql: &str) -> anyhow::Result<(Vec<TextSet>, Option<anyhow::Error>)> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut conn = d.pool().get_conn().await.map_err(|e| error::convert(e, None))?;
        let (sets, err) = text_sets(&mut conn, sql).await;
        match err {
            None => return Ok((sets, None)),
            Some(e) if sets.is_empty() && attempt == 1 && !matches!(e, mysql_async::Error::Server(_)) => {
                tracing::debug!("metadata connection failed, retrying: {e}");
                drop(conn);
                continue;
            }
            Some(e) if sets.is_empty() => return Err(error::convert(e, Some(sql))),
            Some(e) => return Ok((sets, Some(error::convert(e, Some(sql))))),
        }
    }
}

fn get(row: &[Option<String>], i: usize) -> Option<&str> {
    row.get(i).and_then(|v| v.as_deref())
}

fn get_u64(row: &[Option<String>], i: usize) -> Option<u64> {
    get(row, i).and_then(|v| v.trim().parse().ok())
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn table_type_kind(t: &str) -> Option<ObjectKind> {
    match t.to_ascii_uppercase().as_str() {
        "BASE TABLE" | "SYSTEM VERSIONED" | "TEMPORARY" => Some(ObjectKind::Table),
        "VIEW" | "SYSTEM VIEW" => Some(ObjectKind::View),
        "SEQUENCE" => Some(ObjectKind::Sequence),
        _ => None,
    }
}

fn table_types(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::View => "('VIEW', 'SYSTEM VIEW')",
        ObjectKind::Sequence => "('SEQUENCE')",
        _ => "('BASE TABLE', 'SYSTEM VERSIONED', 'TEMPORARY')",
    }
}

fn schema_of(d: &MySqlDriver, schema: Option<&str>) -> anyhow::Result<String> {
    match schema.map(str::to_string).filter(|s| !s.is_empty()).or_else(|| d.current_database()) {
        Some(s) => Ok(s),
        None => bail!("no database selected"),
    }
}

pub async fn catalog(d: &MySqlDriver) -> anyhow::Result<Catalog> {
    let sql = "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME; \
               SELECT TABLE_SCHEMA, TABLE_TYPE, COUNT(*) FROM information_schema.TABLES \
                 GROUP BY TABLE_SCHEMA, TABLE_TYPE; \
               SELECT ROUTINE_SCHEMA, ROUTINE_TYPE, COUNT(*) FROM information_schema.ROUTINES \
                 GROUP BY ROUTINE_SCHEMA, ROUTINE_TYPE; \
               SELECT TRIGGER_SCHEMA, COUNT(*) FROM information_schema.TRIGGERS GROUP BY TRIGGER_SCHEMA; \
               SELECT EVENT_SCHEMA, COUNT(*) FROM information_schema.EVENTS GROUP BY EVENT_SCHEMA";
    let (sets, err) = meta_sets(d, sql).await?;
    if let Some(e) = &err {
        tracing::debug!("catalog: {e:#}");
    }
    let mut counts: HashMap<(String, ObjectKind), u64> = HashMap::new();
    let mut add = |schema: Option<&str>, kind: Option<ObjectKind>, n: Option<u64>| {
        if let (Some(s), Some(k), Some(n)) = (schema, kind, n) {
            *counts.entry((s.to_string(), k)).or_default() += n;
        }
    };
    for r in sets.get(1).map(|s| &s.rows[..]).unwrap_or_default() {
        add(get(r, 0), get(r, 1).and_then(table_type_kind), get_u64(r, 2));
    }
    for r in sets.get(2).map(|s| &s.rows[..]).unwrap_or_default() {
        let kind = match get(r, 1).map(str::to_ascii_uppercase).as_deref() {
            Some("FUNCTION") => Some(ObjectKind::Function),
            Some("PROCEDURE") => Some(ObjectKind::Procedure),
            _ => None,
        };
        add(get(r, 0), kind, get_u64(r, 2));
    }
    for r in sets.get(3).map(|s| &s.rows[..]).unwrap_or_default() {
        add(get(r, 0), Some(ObjectKind::Trigger), get_u64(r, 1));
    }
    for r in sets.get(4).map(|s| &s.rows[..]).unwrap_or_default() {
        add(get(r, 0), Some(ObjectKind::Other), get_u64(r, 1));
    }
    // Whether a count is known: a statement that failed (privileges) leaves its kind unknown.
    let known = |i: usize| sets.len() > i;
    let kinds = object_kinds(d.is_mariadb());
    let schemas = sets
        .first()
        .map(|s| &s.rows[..])
        .unwrap_or_default()
        .iter()
        .filter_map(|r| get(r, 0))
        .map(|name| {
            let set_of = |k: ObjectKind| match k {
                ObjectKind::Table | ObjectKind::View | ObjectKind::Sequence => 1,
                ObjectKind::Function | ObjectKind::Procedure => 2,
                ObjectKind::Trigger => 3,
                _ => 4,
            };
            SchemaSummary {
                name: name.to_string(),
                counts: kinds
                    .iter()
                    .map(|k| {
                        let n = counts.get(&(name.to_string(), *k)).copied().unwrap_or(0);
                        (*k, known(set_of(*k)).then_some(n))
                    })
                    .collect(),
                system: SYSTEM_SCHEMAS.iter().any(|s| s.eq_ignore_ascii_case(name)),
            }
        })
        .collect();
    Ok(Catalog { schemas, default_schema: d.current_database(), flat: false })
}

/// Object groups shown under each database. Events are [`ObjectKind::Other`].
pub fn object_kinds(mariadb: bool) -> Vec<ObjectKind> {
    let mut k =
        vec![ObjectKind::Table, ObjectKind::View, ObjectKind::Function, ObjectKind::Procedure, ObjectKind::Trigger];
    if mariadb {
        k.push(ObjectKind::Sequence);
    }
    k.push(ObjectKind::Other);
    k
}

pub async fn list_objects(d: &MySqlDriver, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    let schema = schema_of(d, req.schema.as_deref())?;
    let s = lit(&schema);
    let filter = req.filter.as_deref();
    let kinds = match req.kind {
        Some(k) => vec![k],
        None => object_kinds(d.is_mariadb()),
    };
    let mut out = Vec::new();
    for kind in kinds {
        let sql = match kind {
            ObjectKind::Table | ObjectKind::View | ObjectKind::Sequence => format!(
                "SELECT TABLE_NAME, ENGINE, TABLE_ROWS, TABLE_COMMENT FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = {s} AND TABLE_TYPE IN {}{} ORDER BY TABLE_NAME",
                table_types(kind),
                name_filter("TABLE_NAME", filter)
            ),
            ObjectKind::Function | ObjectKind::Procedure => format!(
                "SELECT ROUTINE_NAME, DTD_IDENTIFIER, ROUTINE_COMMENT FROM information_schema.ROUTINES \
                 WHERE ROUTINE_SCHEMA = {s} AND ROUTINE_TYPE = '{}'{} ORDER BY ROUTINE_NAME",
                if kind == ObjectKind::Function { "FUNCTION" } else { "PROCEDURE" },
                name_filter("ROUTINE_NAME", filter)
            ),
            ObjectKind::Trigger => format!(
                "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION \
                 FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = {s}{} ORDER BY TRIGGER_NAME",
                name_filter("TRIGGER_NAME", filter)
            ),
            ObjectKind::Other => format!(
                "SELECT EVENT_NAME, STATUS, EVENT_TYPE, EVENT_COMMENT FROM information_schema.EVENTS \
                 WHERE EVENT_SCHEMA = {s}{} ORDER BY EVENT_NAME",
                name_filter("EVENT_NAME", filter)
            ),
            _ => continue,
        };
        let (sets, err) = meta_sets(d, &sql).await?;
        if let Some(e) = err {
            return Err(e);
        }
        let rows = sets.into_iter().next().map(|s| s.rows).unwrap_or_default();
        for r in rows {
            let Some(name) = get(&r, 0) else { continue };
            let mut o = ObjectSummary::new(kind, Some(&schema), name);
            match kind {
                ObjectKind::Table | ObjectKind::View | ObjectKind::Sequence => {
                    if kind == ObjectKind::Table {
                        o.detail = non_empty(get(&r, 1));
                        o.row_estimate = get_u64(&r, 2);
                    }
                    o.comment = non_empty(get(&r, 3)).filter(|c| !c.eq_ignore_ascii_case("VIEW"));
                }
                ObjectKind::Function | ObjectKind::Procedure => {
                    if kind == ObjectKind::Function {
                        o.detail = non_empty(get(&r, 1)).map(|t| format!("returns {t}"));
                    }
                    o.comment = non_empty(get(&r, 2));
                }
                ObjectKind::Trigger => {
                    o.table = non_empty(get(&r, 1));
                    o.detail =
                        Some(format!("{} {}", get(&r, 2).unwrap_or(""), get(&r, 3).unwrap_or("")).trim().to_string());
                }
                _ => {
                    let status = get(&r, 1).unwrap_or("").to_ascii_lowercase().replace('_', " ");
                    let typ = get(&r, 2).unwrap_or("").to_ascii_lowercase();
                    o.detail = Some(format!("event, {typ}, {status}"));
                    o.comment = non_empty(get(&r, 3));
                }
            }
            out.push(o);
            if req.limit.is_some_and(|l| out.len() >= l) {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

pub async fn table_details(d: &MySqlDriver, table: &TableRef) -> anyhow::Result<TableDetails> {
    let schema = schema_of(d, table.schema.as_deref())?;
    let (s, t) = (lit(&schema), lit(&table.name));
    let qualified = Dialect::MySql.qualified(&TableRef::new(Some(&schema), table.name.clone()));
    let sql = format!(
        "SELECT TABLE_TYPE, ENGINE, TABLE_ROWS, DATA_LENGTH, INDEX_LENGTH, TABLE_COMMENT, TABLE_COLLATION, \
           ROW_FORMAT, AUTO_INCREMENT, CREATE_TIME, UPDATE_TIME \
         FROM information_schema.TABLES WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}; \
         SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA, COLUMN_COMMENT, \
           GENERATION_EXPRESSION \
         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t} ORDER BY ORDINAL_POSITION; \
         SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE, SUB_PART \
         FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t} \
         ORDER BY INDEX_NAME = 'PRIMARY' DESC, INDEX_NAME, SEQ_IN_INDEX; \
         SELECT k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, \
           k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE \
         FROM information_schema.KEY_COLUMN_USAGE k \
         JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
           ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
           AND r.TABLE_NAME = k.TABLE_NAME \
         WHERE k.TABLE_SCHEMA = {s} AND k.TABLE_NAME = {t} AND k.REFERENCED_TABLE_NAME IS NOT NULL \
         ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION; \
         SELECT TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT \
         FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = {s} AND EVENT_OBJECT_TABLE = {t} \
         ORDER BY ACTION_TIMING DESC, EVENT_MANIPULATION, ACTION_ORDER; \
         SHOW CREATE TABLE {qualified}"
    );
    let (sets, err) = meta_sets(d, &sql).await?;
    if sets.len() < 5 {
        // One of the information_schema queries failed.
        return Err(err.unwrap_or_else(|| anyhow::anyhow!("incomplete metadata for {qualified}")));
    }
    let info = sets[0].rows.first();
    let ddl = sets.get(5).and_then(|set| {
        let i = set.col("Create Table").or_else(|| set.col("Create View")).unwrap_or(1);
        set.rows.first().and_then(|r| get(r, i)).map(str::to_string)
    });
    if info.is_none() && sets[1].rows.is_empty() && ddl.is_none() {
        bail!("{} not found", TableRef::new(Some(&schema), table.name.clone()).display());
    }
    let mut details =
        TableDetails { table: TableRef::new(Some(&schema), table.name.clone()), ddl, ..Default::default() };
    details.kind = Some(info.and_then(|r| get(r, 0)).and_then(table_type_kind).unwrap_or(ObjectKind::Table));

    // Indexes (the primary key comes first).
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for r in &sets[2].rows {
        let Some(name) = get(r, 0) else { continue };
        let col = match (get(r, 2), get_u64(r, 4)) {
            (Some(c), Some(len)) => format!("{c}({len})"),
            (Some(c), None) => c.to_string(),
            (None, _) => "(expression)".to_string(),
        };
        if get(r, 0) == Some("PRIMARY")
            && let Some(c) = get(r, 2)
        {
            details.primary_key.push(c.to_string());
        }
        match indexes.last_mut() {
            Some(ix) if ix.name == name => ix.columns.push(col),
            _ => indexes.push(IndexInfo {
                name: name.to_string(),
                columns: vec![col],
                unique: get(r, 1).map(str::trim) == Some("0"),
                primary: name == "PRIMARY",
                method: non_empty(get(r, 3)),
                definition: None,
            }),
        }
    }
    details.indexes = indexes;

    let mariadb = d.is_mariadb();
    for r in &sets[1].rows {
        let Some(name) = get(r, 0) else { continue };
        let data_type = get(r, 1).unwrap_or("");
        let column_type = get(r, 2).unwrap_or(data_type);
        let extra = get(r, 5).unwrap_or("").trim();
        let upper = extra.to_ascii_uppercase();
        let generated = upper.contains("GENERATED") && !upper.contains("DEFAULT_GENERATED");
        let mut extra_text = extra.to_string();
        if generated && let Some(expr) = non_empty(get(r, 7)) {
            extra_text = format!("{extra_text} AS ({expr})");
        }
        let mut default = get(r, 4).map(str::to_string);
        if mariadb && default.as_deref() == Some("NULL") {
            // MariaDB reports defaults as SQL expressions, and "no default" as the expression NULL.
            default = None;
        }
        details.columns.push(ColumnInfo {
            name: name.to_string(),
            data_type: column_type.to_string(),
            kind: types::kind_from_declared(data_type, column_type),
            nullable: get(r, 3).is_some_and(|v| v.eq_ignore_ascii_case("YES")),
            default,
            pk: details.primary_key.iter().position(|p| p == name).map(|i| i as u32 + 1),
            extra: Some(extra_text).filter(|e| !e.is_empty()),
            read_only: generated,
            comment: non_empty(get(r, 6)),
        });
    }

    // Foreign keys, one row per column.
    let mut fks: Vec<ForeignKeyInfo> = Vec::new();
    for r in &sets[3].rows {
        let Some(name) = get(r, 0) else { continue };
        let col = get(r, 1).unwrap_or("").to_string();
        let ref_col = get(r, 4).unwrap_or("").to_string();
        match fks.last_mut() {
            Some(fk) if fk.name == name => {
                fk.columns.push(col);
                fk.ref_columns.push(ref_col);
            }
            _ => fks.push(ForeignKeyInfo {
                name: name.to_string(),
                columns: vec![col],
                ref_table: TableRef::new(get(r, 2), get(r, 3).unwrap_or("")),
                ref_columns: vec![ref_col],
                on_update: non_empty(get(r, 5)),
                on_delete: non_empty(get(r, 6)),
            }),
        }
    }
    details.foreign_keys = fks;

    for r in &sets[4].rows {
        let Some(name) = get(r, 0) else { continue };
        let timing = format!("{} {}", get(r, 1).unwrap_or(""), get(r, 2).unwrap_or("")).trim().to_string();
        let body = get(r, 3).unwrap_or("");
        details.triggers.push(TriggerInfo {
            name: name.to_string(),
            definition: Some(format!(
                "CREATE TRIGGER {} {timing} ON {qualified} FOR EACH ROW {body}",
                Dialect::MySql.quote_ident(name)
            )),
            timing: Some(timing),
        });
    }

    if let Some(r) = info {
        details.row_estimate = if details.kind == Some(ObjectKind::Table) { get_u64(r, 2) } else { None };
        details.comment = non_empty(get(r, 5)).filter(|c| !c.eq_ignore_ascii_case("VIEW"));
        let mut extra = Vec::new();
        if let Some(e) = non_empty(get(r, 1)) {
            extra.push(("Engine".to_string(), e));
        }
        if let Some(n) = details.row_estimate {
            extra.push(("Rows (estimate)".to_string(), format::group_digits(n)));
        }
        if let Some(n) = get_u64(r, 3) {
            extra.push(("Data size".to_string(), format::bytes(n)));
        }
        if let Some(n) = get_u64(r, 4) {
            extra.push(("Index size".to_string(), format::bytes(n)));
        }
        for (label, i) in
            [("Collation", 6), ("Row format", 7), ("Next auto increment", 8), ("Created", 9), ("Updated", 10)]
        {
            if let Some(v) = non_empty(get(r, i)) {
                extra.push((label.to_string(), v));
            }
        }
        details.extra = extra;
    }
    if let Some(e) = err {
        tracing::debug!("table_details {qualified}: {e:#}");
    }
    Ok(details)
}

pub async fn definition(d: &MySqlDriver, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
    let schema = schema_of(d, obj.schema.as_deref())?;
    let name = Dialect::MySql.qualified(&TableRef::new(Some(&schema), obj.name.clone()));
    let what = match obj.kind.unwrap_or(ObjectKind::Table) {
        ObjectKind::View => "VIEW",
        ObjectKind::Function => "FUNCTION",
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::Trigger => "TRIGGER",
        ObjectKind::Sequence => "SEQUENCE",
        ObjectKind::Other => "EVENT",
        ObjectKind::Table => "TABLE",
        _ => return Ok(None),
    };
    let (sets, err) = meta_sets(d, &format!("SHOW CREATE {what} {name}")).await?;
    if let Some(e) = err {
        return Err(e);
    }
    let Some(set) = sets.first() else { return Ok(None) };
    let Some(i) = set
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("SQL Original Statement"))
        .or_else(|| set.columns.iter().position(|c| c.to_ascii_lowercase().starts_with("create ")))
    else {
        return Ok(None);
    };
    Ok(set.rows.first().and_then(|r| get(r, i)).map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_survive_any_sql_mode() {
        assert_eq!(lit("it's"), "'it''s'");
        assert_eq!(lit("a\\b"), "_utf8mb4 X'615C62'");
    }

    #[test]
    fn filters_escape_wildcards() {
        assert_eq!(name_filter("N", None), "");
        assert_eq!(name_filter("N", Some("  ")), "");
        assert_eq!(name_filter("N", Some("Ord_er%")), " AND LOWER(N) LIKE '%ord!_er!%%' ESCAPE '!'");
    }

    #[test]
    fn maps_table_types() {
        assert_eq!(table_type_kind("BASE TABLE"), Some(ObjectKind::Table));
        assert_eq!(table_type_kind("SYSTEM VIEW"), Some(ObjectKind::View));
        assert_eq!(table_type_kind("SEQUENCE"), Some(ObjectKind::Sequence));
        assert_eq!(table_type_kind("weird"), None);
    }
}
