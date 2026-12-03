//! Temporary objects.
//!
//! DuckDB keeps `TEMP` tables, views, macros and sequences per connection, so the metadata connection
//! never sees the ones made in the editor. They are listed from the query connection instead, as the
//! system schema `temp.main` (when that connection is busy streaming, the last listing is reused).

use anyhow::bail;
use sag_core::*;

use crate::exec::ExecConn;

pub(crate) const TEMP_SCHEMA: &str = "temp.main";

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn num(s: &Option<String>) -> Option<u64> {
    s.as_deref().and_then(|v| v.parse::<i64>().ok()).map(|n| n.max(0) as u64)
}

/// Whether a sidebar schema name means the temporary schema.
pub(crate) fn is_temp_schema(schema: Option<&str>) -> bool {
    matches!(schema, Some("temp.main" | "temp"))
}

/// Whether a (normalized) table reference points at a temporary object.
pub(crate) fn is_temp_table(t: &TableRef) -> bool {
    t.catalog.as_deref() == Some("temp") || (t.catalog.is_none() && is_temp_schema(t.schema.as_deref()))
}

/// `temp.main` with its object counts, or `None` when the connection has no temporary objects.
pub(crate) fn summary(c: &mut ExecConn) -> anyhow::Result<Option<SchemaSummary>> {
    let rows = c.query_text(
        "SELECT
            (SELECT count(*) FROM duckdb_tables() WHERE database_name = 'temp')::VARCHAR,
            (SELECT count(*) FROM duckdb_views() WHERE database_name = 'temp' AND NOT internal)::VARCHAR,
            (SELECT count(*) FROM duckdb_functions() WHERE database_name = 'temp' AND NOT internal
                AND function_type IN ('macro', 'table_macro'))::VARCHAR,
            (SELECT count(*) FROM duckdb_indexes() WHERE database_name = 'temp')::VARCHAR,
            (SELECT count(*) FROM duckdb_sequences() WHERE database_name = 'temp')::VARCHAR",
    )?;
    let Some(row) = rows.first() else { return Ok(None) };
    let n: Vec<u64> = row.iter().map(|v| num(v).unwrap_or(0)).collect();
    if n.iter().sum::<u64>() == 0 {
        return Ok(None);
    }
    let kinds = [ObjectKind::Table, ObjectKind::View, ObjectKind::Function, ObjectKind::Index, ObjectKind::Sequence];
    let counts = kinds.iter().zip(n).map(|(k, c)| (*k, Some(c))).collect();
    Ok(Some(SchemaSummary { name: TEMP_SCHEMA.to_string(), counts, system: true }))
}

pub(crate) fn list_objects(c: &mut ExecConn, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    let kind = req.kind.unwrap_or(ObjectKind::Table);
    let f = lit(req.filter.as_deref().unwrap_or(""));
    let sql = match kind {
        ObjectKind::Table => format!(
            "SELECT table_name, NULL::VARCHAR, NULL::VARCHAR, estimated_size::VARCHAR, comment FROM duckdb_tables()
             WHERE database_name = 'temp' AND table_name ILIKE '%' || {f} || '%' ORDER BY 1"
        ),
        ObjectKind::View => format!(
            "SELECT view_name, NULL::VARCHAR, NULL::VARCHAR, NULL::VARCHAR, comment FROM duckdb_views()
             WHERE database_name = 'temp' AND NOT internal AND view_name ILIKE '%' || {f} || '%' ORDER BY 1"
        ),
        ObjectKind::Function => format!(
            "SELECT function_name, NULL::VARCHAR, CASE WHEN function_type = 'table_macro' THEN 'table ' ELSE '' END
                || '(' || array_to_string(parameters, ', ') || ')', NULL::VARCHAR, comment
             FROM duckdb_functions() WHERE database_name = 'temp' AND NOT internal
                AND function_type IN ('macro', 'table_macro') AND function_name ILIKE '%' || {f} || '%' ORDER BY 1"
        ),
        ObjectKind::Index => format!(
            "SELECT index_name, table_name, expressions, NULL::VARCHAR, comment FROM duckdb_indexes()
             WHERE database_name = 'temp' AND index_name ILIKE '%' || {f} || '%' ORDER BY 1"
        ),
        ObjectKind::Sequence => format!(
            "SELECT sequence_name, NULL::VARCHAR, NULL::VARCHAR, NULL::VARCHAR, comment FROM duckdb_sequences()
             WHERE database_name = 'temp' AND sequence_name ILIKE '%' || {f} || '%' ORDER BY 1"
        ),
        _ => return Ok(Vec::new()),
    };
    let mut out: Vec<ObjectSummary> = c
        .query_text(&sql)?
        .into_iter()
        .map(|r| ObjectSummary {
            kind: Some(kind),
            schema: Some(TEMP_SCHEMA.to_string()),
            name: r[0].clone().unwrap_or_default(),
            table: r[1].clone(),
            detail: r[2].clone(),
            row_estimate: num(&r[3]),
            comment: r[4].clone(),
        })
        .collect();
    if let Some(limit) = req.limit {
        out.truncate(limit);
    }
    Ok(out)
}

pub(crate) fn table_details(c: &mut ExecConn, table: &TableRef) -> anyhow::Result<TableDetails> {
    let name = lit(&table.name);
    let found = c.query_text(&format!(
        "SELECT 'table', sql, estimated_size::VARCHAR, comment FROM duckdb_tables()
            WHERE database_name = 'temp' AND table_name = {name}
         UNION ALL
         SELECT 'view', sql, NULL::VARCHAR, comment FROM duckdb_views()
            WHERE database_name = 'temp' AND view_name = {name}"
    ))?;
    let Some(found) = found.into_iter().next() else {
        bail!("{} was not found", table.display());
    };
    let is_table = found[0].as_deref() == Some("table");
    let primary_key: Vec<String> = c
        .query_text(&format!(
            "SELECT unnest(constraint_column_names) FROM duckdb_constraints()
             WHERE database_name = 'temp' AND table_name = {name} AND constraint_type = 'PRIMARY KEY'"
        ))?
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    let columns = c
        .query_text(&format!(
            "SELECT column_name, data_type, is_nullable::VARCHAR, column_default, comment FROM duckdb_columns()
             WHERE database_name = 'temp' AND table_name = {name} ORDER BY column_index"
        ))?
        .into_iter()
        .map(|r| {
            let name = r[0].clone().unwrap_or_default();
            let data_type = r[1].clone().unwrap_or_default();
            ColumnInfo {
                kind: ValueKind::from_type_name(&data_type),
                pk: primary_key.iter().position(|k| *k == name).map(|i| i as u32 + 1),
                name,
                data_type,
                nullable: r[2].as_deref() != Some("false"),
                default: r[3].clone(),
                extra: None,
                read_only: false,
                comment: r[4].clone(),
            }
        })
        .collect();
    let estimate = num(&found[2]);
    let mut extra = vec![("Temporary".to_string(), "yes".to_string())];
    if let Some(n) = estimate {
        extra.push(("Estimated rows".to_string(), sag_core::format::group_digits(n)));
    }
    Ok(TableDetails {
        table: TableRef { catalog: Some("temp".into()), schema: Some("main".into()), name: table.name.clone() },
        kind: Some(if is_table { ObjectKind::Table } else { ObjectKind::View }),
        columns,
        primary_key,
        rowid: is_table.then(|| "rowid".to_string()),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        triggers: Vec::new(),
        ddl: found[1].clone(),
        row_estimate: estimate,
        comment: found[3].clone(),
        extra,
    })
}

pub(crate) fn definition(c: &mut ExecConn, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
    let name = lit(&obj.name);
    let sql = match obj.kind.unwrap_or(ObjectKind::Other) {
        ObjectKind::Table => {
            format!("SELECT sql FROM duckdb_tables() WHERE database_name = 'temp' AND table_name = {name}")
        }
        ObjectKind::View => {
            format!("SELECT sql FROM duckdb_views() WHERE database_name = 'temp' AND view_name = {name}")
        }
        ObjectKind::Index => {
            format!("SELECT sql FROM duckdb_indexes() WHERE database_name = 'temp' AND index_name = {name}")
        }
        ObjectKind::Sequence => {
            format!("SELECT sql FROM duckdb_sequences() WHERE database_name = 'temp' AND sequence_name = {name}")
        }
        ObjectKind::Function => format!(
            "SELECT 'CREATE TEMP MACRO ' || function_name || '(' || array_to_string(parameters, ', ') || ') AS '
                || CASE WHEN function_type = 'table_macro' THEN 'TABLE ' ELSE '' END || macro_definition || ';'
             FROM duckdb_functions() WHERE database_name = 'temp' AND function_name = {name}
                AND function_type IN ('macro', 'table_macro')"
        ),
        _ => return Ok(None),
    };
    let rows = c.query_text(&sql)?;
    let parts: Vec<String> = rows.into_iter().filter_map(|r| r[0].clone()).collect();
    Ok(if parts.is_empty() { None } else { Some(parts.join("\n\n")) })
}

pub(crate) fn count(c: &mut ExecConn, sql: &str) -> anyhow::Result<Option<u64>> {
    let rows = c.query_text(&format!("SELECT ({sql})::VARCHAR"))?;
    Ok(rows.first().and_then(|r| num(&r[0])))
}

/// Saves edits that touch temporary tables, on the connection that owns them.
pub(crate) fn apply(c: &mut ExecConn, changes: &[Change], in_tx: bool) -> anyhow::Result<u64> {
    if in_tx {
        bail!("finish the open transaction (COMMIT or ROLLBACK) before saving edits to temporary tables");
    }
    c.exec_count("BEGIN TRANSACTION")?;
    for (i, change) in changes.iter().enumerate() {
        let sql = Dialect::DuckDb.change_sql(change);
        let fail = match c.exec_count(&sql) {
            Err(e) => Some(e.context(format!("change {}: {sql}", i + 1))),
            Ok(n) if !matches!(change, Change::Insert { .. }) && n != Some(1) => Some(anyhow::anyhow!(
                "change {} affected {} rows instead of 1, nothing was saved: {sql}",
                i + 1,
                n.unwrap_or(0)
            )),
            Ok(_) => None,
        };
        if let Some(e) = fail {
            let _ = c.exec_count("ROLLBACK");
            return Err(e);
        }
    }
    c.exec_count("COMMIT")?;
    Ok(changes.len() as u64)
}
