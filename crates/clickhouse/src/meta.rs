//! Catalog and structure from `system.*` tables.

use std::collections::BTreeMap;

use sag_core::{
    Catalog, ColumnInfo, Dialect, IndexInfo, ListRequest, ObjectKind, ObjectRef, ObjectSummary, SchemaSummary,
    TableDetails, TableRef,
};

use crate::{ClickHouseDriver, Purpose, types};

const SYSTEM_DATABASES: &[&str] = &["system", "INFORMATION_SCHEMA", "information_schema"];

fn lit(s: &str) -> String {
    Dialect::ClickHouse.string_literal(s)
}

fn ident(s: &str) -> String {
    Dialect::ClickHouse.quote_ident(s)
}

/// The sidebar group a table engine belongs to.
pub fn engine_kind(engine: &str) -> ObjectKind {
    match engine {
        "View" | "LiveView" | "WindowView" => ObjectKind::View,
        "MaterializedView" => ObjectKind::MaterializedView,
        "Dictionary" => ObjectKind::Dictionary,
        _ => ObjectKind::Table,
    }
}

/// SQL condition on `engine` selecting one sidebar group.
fn engine_filter(kind: ObjectKind) -> Option<&'static str> {
    Some(match kind {
        ObjectKind::Table => "engine NOT IN ('View', 'LiveView', 'WindowView', 'MaterializedView', 'Dictionary')",
        ObjectKind::View => "engine IN ('View', 'LiveView', 'WindowView')",
        ObjectKind::MaterializedView => "engine = 'MaterializedView'",
        ObjectKind::Dictionary => "engine = 'Dictionary'",
        _ => return None,
    })
}

fn cell(row: &[Option<String>], i: usize) -> Option<String> {
    row.get(i).cloned().flatten()
}

fn num(row: &[Option<String>], i: usize) -> Option<u64> {
    cell(row, i).and_then(|s| s.trim().parse().ok())
}

pub async fn catalog(d: &ClickHouseDriver) -> anyhow::Result<Catalog> {
    let (dbs, counts, functions) = tokio::join!(
        d.query_rows("SELECT name FROM system.databases ORDER BY name", Purpose::Meta),
        d.query_rows(
            "SELECT database, engine, count() FROM system.tables WHERE NOT is_temporary GROUP BY database, engine",
            Purpose::Meta,
        ),
        d.query_rows(
            "SELECT count() FROM system.functions WHERE origin IN ('SQLUserDefined', 'ExecutableUserDefined')",
            Purpose::Meta,
        ),
    );
    let dbs = dbs?;
    let counts = counts?;
    // Functions are global; they are listed under the session's database.
    let functions = functions.ok().and_then(|r| r.first().and_then(|row| num(row, 0))).unwrap_or(0);
    let mut per_db: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    for row in &counts {
        let (Some(db), Some(engine)) = (cell(row, 0), cell(row, 1)) else { continue };
        let n = num(row, 2).unwrap_or(0);
        let slot = match engine_kind(&engine) {
            ObjectKind::Table => 0,
            ObjectKind::View => 1,
            ObjectKind::MaterializedView => 2,
            _ => 3,
        };
        per_db.entry(db).or_default()[slot] += n;
    }
    let default_db = d.current_database();
    let schemas = dbs
        .iter()
        .filter_map(|r| cell(r, 0))
        .map(|name| {
            let c = per_db.get(&name).copied().unwrap_or_default();
            let mut counts = vec![
                (ObjectKind::Table, Some(c[0])),
                (ObjectKind::View, Some(c[1])),
                (ObjectKind::MaterializedView, Some(c[2])),
                (ObjectKind::Dictionary, Some(c[3])),
            ];
            if name == default_db {
                counts.push((ObjectKind::Function, Some(functions)));
            }
            SchemaSummary { system: SYSTEM_DATABASES.contains(&name.as_str()), name, counts }
        })
        .collect();
    Ok(Catalog { schemas, default_schema: Some(default_db), flat: false })
}

pub async fn list_objects(d: &ClickHouseDriver, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    let kind = req.kind.unwrap_or(ObjectKind::Table);
    let db = req.schema.clone().unwrap_or_else(|| d.current_database());
    let filter = req
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(|f| format!(" AND positionCaseInsensitiveUTF8(name, {}) > 0", lit(f)))
        .unwrap_or_default();
    let limit = req.limit.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    if kind == ObjectKind::Function {
        let sql = format!(
            "SELECT name, origin FROM system.functions WHERE origin IN ('SQLUserDefined', 'ExecutableUserDefined'){filter} \
             ORDER BY name{limit}"
        );
        let rows = d.query_rows(&sql, Purpose::Meta).await?;
        return Ok(rows
            .iter()
            .filter_map(|r| {
                let name = cell(r, 0)?;
                let mut o = ObjectSummary::new(ObjectKind::Function, Some(&db), name);
                o.detail = cell(r, 1).map(|o| if o == "SQLUserDefined" { "SQL".into() } else { "executable".into() });
                Some(o)
            })
            .collect());
    }
    let Some(engines) = engine_filter(kind) else { return Ok(Vec::new()) };
    let sql = format!(
        "SELECT name, engine, total_rows, comment FROM system.tables \
         WHERE database = {} AND NOT is_temporary AND {engines}{filter} ORDER BY name{limit}",
        lit(&db)
    );
    let rows = d.query_rows(&sql, Purpose::Meta).await?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            let name = cell(r, 0)?;
            let mut o = ObjectSummary::new(kind, Some(&db), name);
            o.detail = cell(r, 1);
            o.row_estimate = num(r, 2);
            o.comment = cell(r, 3).filter(|c| !c.is_empty());
            Some(o)
        })
        .collect())
}

/// Splits a key expression (`a, toDate(b), c`) at its top-level commas.
pub fn split_key(expr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut cur = String::new();
    for ch in expr.chars() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '`' | '"' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                '(' | '[' => {
                    depth += 1;
                    cur.push(ch);
                }
                ')' | ']' => {
                    depth -= 1;
                    cur.push(ch);
                }
                ',' if depth == 0 => out.push(std::mem::take(&mut cur).trim().to_string()),
                _ => cur.push(ch),
            },
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    // `tuple()` means no key.
    out.retain(|p| !p.is_empty() && p != "tuple()");
    out
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('`').and_then(|x| x.strip_suffix('`')).unwrap_or(s)
}

pub async fn table_details(d: &ClickHouseDriver, table: &TableRef) -> anyhow::Result<TableDetails> {
    let db = table.schema.clone().unwrap_or_else(|| d.current_database());
    let where_table = format!("database = {} AND table = {}", lit(&db), lit(&table.name));
    let qualified = format!("{}.{}", ident(&db), ident(&table.name));
    let tables_sql = format!(
        "SELECT engine, engine_full, total_rows, total_bytes, partition_key, sorting_key, primary_key, sampling_key, \
         comment, metadata_modification_time, create_table_query FROM system.tables \
         WHERE database = {} AND name = {}",
        lit(&db),
        lit(&table.name)
    );
    let columns_sql = format!(
        "SELECT name, type, default_kind, default_expression, comment, is_in_primary_key, is_in_sorting_key, \
         compression_codec FROM system.columns WHERE {where_table} ORDER BY position"
    );
    let indexes_sql =
        format!("SELECT name, type, expr, granularity FROM system.data_skipping_indices WHERE {where_table}");
    let (t, cols, idx) = tokio::join!(
        d.query_rows(&tables_sql, Purpose::Meta),
        d.query_rows(&columns_sql, Purpose::Meta),
        d.query_rows(&indexes_sql, Purpose::Meta),
    );
    let t = t?;
    let cols = cols?;
    let Some(t) = t.into_iter().next() else {
        anyhow::bail!("{} does not exist", table.display());
    };
    let engine = cell(&t, 0).unwrap_or_default();
    let kind = engine_kind(&engine);
    let show = if kind == ObjectKind::Dictionary {
        format!("SHOW CREATE DICTIONARY {qualified}")
    } else {
        format!("SHOW CREATE TABLE {qualified}")
    };
    let ddl = match d.query_rows(&show, Purpose::Meta).await {
        Ok(rows) => rows.into_iter().next().and_then(|r| cell(&r, 0)),
        Err(_) => cell(&t, 10),
    };
    let primary = split_key(&cell(&t, 6).unwrap_or_default());
    let primary_names: Vec<String> = primary.iter().map(|p| unquote(p).to_string()).collect();
    let mut columns = Vec::with_capacity(cols.len());
    for r in &cols {
        let Some(name) = cell(r, 0) else { continue };
        let data_type = cell(r, 1).unwrap_or_default();
        let info = types::classify(&data_type);
        let default_kind = cell(r, 2).unwrap_or_default();
        let default_expr = cell(r, 3).filter(|s| !s.is_empty());
        let pk = primary_names.iter().position(|p| *p == name).map(|i| i as u32 + 1);
        let codec = cell(r, 7).filter(|s| !s.is_empty());
        let mut extra = Vec::new();
        match default_kind.as_str() {
            "MATERIALIZED" | "ALIAS" | "EPHEMERAL" => {
                extra.push(format!("{default_kind} {}", default_expr.clone().unwrap_or_default()).trim().to_string())
            }
            _ => {}
        }
        if cell(r, 6).as_deref() == Some("1") && pk.is_none() {
            extra.push("sorting key".into());
        }
        if let Some(c) = codec {
            extra.push(c);
        }
        columns.push(ColumnInfo {
            name,
            data_type,
            kind: info.kind,
            nullable: info.nullable,
            default: if default_kind == "DEFAULT" { default_expr } else { None },
            pk,
            extra: if extra.is_empty() { None } else { Some(extra.join(", ")) },
            read_only: matches!(default_kind.as_str(), "MATERIALIZED" | "ALIAS"),
            comment: cell(r, 4).filter(|c| !c.is_empty()),
        });
    }
    let primary_key: Vec<String> =
        primary_names.iter().filter(|p| columns.iter().any(|c| &c.name == *p)).cloned().collect();
    let mut indexes = Vec::new();
    if !primary.is_empty() {
        indexes.push(IndexInfo {
            name: "PRIMARY KEY".into(),
            columns: primary.clone(),
            unique: false,
            primary: true,
            method: Some("sparse".into()),
            definition: Some(format!("PRIMARY KEY ({})", primary.join(", "))),
        });
    }
    if let Ok(idx) = idx {
        for r in &idx {
            let Some(name) = cell(r, 0) else { continue };
            let ty = cell(r, 1).unwrap_or_default();
            let expr = cell(r, 2).unwrap_or_default();
            let gran = cell(r, 3).unwrap_or_default();
            indexes.push(IndexInfo {
                definition: Some(format!("INDEX {} {expr} TYPE {ty} GRANULARITY {gran}", ident(&name))),
                name,
                columns: vec![expr],
                unique: false,
                primary: false,
                method: Some(ty),
            });
        }
    }
    let mut extra = Vec::new();
    let mut push = |k: &str, v: Option<String>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            extra.push((k.to_string(), v));
        }
    };
    push("Engine", cell(&t, 1).filter(|s| !s.is_empty()).or_else(|| Some(engine.clone())));
    push("Rows", num(&t, 2).map(sag_core::format::group_digits));
    push("Size", num(&t, 3).map(sag_core::format::bytes));
    push("Partition key", cell(&t, 4));
    push("Sorting key", cell(&t, 5));
    push("Primary key", cell(&t, 6));
    push("Sampling key", cell(&t, 7));
    push("Modified", cell(&t, 9));
    Ok(TableDetails {
        table: TableRef::new(Some(&db), table.name.clone()),
        kind: Some(kind),
        columns,
        primary_key,
        rowid: None,
        indexes,
        foreign_keys: Vec::new(),
        triggers: Vec::new(),
        ddl,
        row_estimate: num(&t, 2),
        comment: cell(&t, 8).filter(|c| !c.is_empty()),
        extra,
    })
}

pub async fn definition(d: &ClickHouseDriver, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
    let db = obj.schema.clone().unwrap_or_else(|| d.current_database());
    let qualified = format!("{}.{}", ident(&db), ident(&obj.name));
    let sql = match obj.kind {
        Some(ObjectKind::Function) => {
            format!("SELECT create_query FROM system.functions WHERE name = {} LIMIT 1", lit(&obj.name))
        }
        Some(ObjectKind::Dictionary) => format!("SHOW CREATE DICTIONARY {qualified}"),
        Some(ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView) | None => {
            format!("SHOW CREATE TABLE {qualified}")
        }
        _ => return Ok(None),
    };
    let rows = d.query_rows(&sql, Purpose::Meta).await?;
    Ok(rows.into_iter().next().and_then(|r| cell(&r, 0)).filter(|s| !s.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_keys() {
        assert_eq!(split_key("a, toDate(b, 'x,y'), `c d`"), vec!["a", "toDate(b, 'x,y')", "`c d`"]);
        assert_eq!(split_key("tuple()"), Vec::<String>::new());
        assert_eq!(split_key(""), Vec::<String>::new());
        assert_eq!(unquote("`c d`"), "c d");
    }

    #[test]
    fn engine_kinds() {
        assert_eq!(engine_kind("MergeTree"), ObjectKind::Table);
        assert_eq!(engine_kind("View"), ObjectKind::View);
        assert_eq!(engine_kind("MaterializedView"), ObjectKind::MaterializedView);
        assert_eq!(engine_kind("Dictionary"), ObjectKind::Dictionary);
        assert!(engine_filter(ObjectKind::Function).is_none());
    }
}
