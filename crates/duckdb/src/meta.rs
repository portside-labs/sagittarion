//! Metadata from DuckDB's `duckdb_*()` table functions, on the second connection.
//!
//! Schemas of the current database are listed by name (`main`); schemas of other attached databases
//! as `database.schema`, which [`MetaConn::resolve`] splits again (the catalog types have no database
//! field, see the crate docs).

use std::sync::Arc;

use anyhow::bail;
use duckdb::{Connection, params};
use sag_core::*;

use crate::exec::Database;

/// Schemas that hold DuckDB's own catalog views.
const SYSTEM_SCHEMAS: [&str; 2] = ["information_schema", "pg_catalog"];

pub(crate) struct MetaConn {
    pub(crate) conn: Connection,
    _db: Arc<Database>,
}

/// A schema resolved to the database it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    pub db: String,
    pub schema: String,
}

/// Separator for names packed into one string (`array_to_string`).
const SEP: char = '\u{1f}';

fn split_list(s: Option<String>) -> Vec<String> {
    match s {
        Some(s) if !s.is_empty() => s.split(SEP).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

/// `[a, "b c"]` (how `duckdb_indexes().expressions` lists index columns) to names.
fn parse_expressions(s: &str) -> Vec<String> {
    let t = s.trim().trim_start_matches('[').trim_end_matches(']');
    t.split(", ")
        .map(|p| {
            let p = p.trim();
            if p.len() >= 2 && p.starts_with('"') && p.ends_with('"') {
                p[1..p.len() - 1].replace("\"\"", "\"")
            } else {
                p.to_string()
            }
        })
        .filter(|p| !p.is_empty())
        .collect()
}

/// A table or view row: is_table, DDL, estimated size, comment, temporary.
type Found = (bool, Option<String>, Option<i64>, Option<String>, bool);

impl MetaConn {
    pub(crate) fn open(db: &Arc<Database>) -> anyhow::Result<MetaConn> {
        // SAFETY: `db` is a live database handle and is kept alive by `_db` for as long as `conn`.
        let conn = unsafe { Connection::open_from_raw(db.raw()) }?;
        Ok(MetaConn { conn, _db: db.clone() })
    }

    pub(crate) fn current(&self) -> anyhow::Result<(String, String)> {
        Ok(self.conn.query_row("SELECT current_database(), current_schema()", [], |r| Ok((r.get(0)?, r.get(1)?)))?)
    }

    pub(crate) fn databases(&self) -> anyhow::Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT database_name FROM duckdb_databases() ORDER BY 1")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Where a schema name from the sidebar lives.
    pub(crate) fn resolve(&self, schema: Option<&str>, catalog: Option<&str>) -> anyhow::Result<Place> {
        let (cur_db, cur_schema) = self.current()?;
        if let Some(db) = catalog {
            return Ok(Place { db: db.to_string(), schema: schema.unwrap_or("main").to_string() });
        }
        let Some(schema) = schema.filter(|s| !s.is_empty()) else {
            return Ok(Place { db: cur_db, schema: cur_schema });
        };
        if SYSTEM_SCHEMAS.contains(&schema) {
            return Ok(Place { db: "system".into(), schema: schema.to_string() });
        }
        let exists: i64 = self.conn.query_row(
            "SELECT count(*) FROM duckdb_schemas() WHERE database_name = ? AND schema_name = ?",
            params![cur_db, schema],
            |r| r.get(0),
        )?;
        if exists == 0
            && let Some((db, sc)) = schema.split_once('.')
            && self.databases()?.iter().any(|d| d == db)
        {
            return Ok(Place { db: db.to_string(), schema: sc.to_string() });
        }
        Ok(Place { db: cur_db, schema: schema.to_string() })
    }

    pub(crate) fn catalog(&self) -> anyhow::Result<Catalog> {
        let (cur_db, cur_schema) = self.current()?;
        let mut st = self.conn.prepare(
            "WITH objs AS (
                SELECT database_name AS db, schema_name AS sc, 'table' AS kind, internal FROM duckdb_tables()
                UNION ALL SELECT database_name, schema_name, 'view', internal FROM duckdb_views()
                UNION ALL SELECT database_name, schema_name, 'function', internal FROM duckdb_functions()
                    WHERE function_type IN ('macro', 'table_macro')
                UNION ALL SELECT database_name, schema_name, 'index', false FROM duckdb_indexes()
                UNION ALL SELECT database_name, schema_name, 'sequence', false FROM duckdb_sequences()
            ),
            counts AS (
                SELECT db, sc,
                    count(*) FILTER (kind = 'table') AS t, count(*) FILTER (kind = 'view') AS v,
                    count(*) FILTER (kind = 'function') AS f, count(*) FILTER (kind = 'index') AS i,
                    count(*) FILTER (kind = 'sequence') AS s
                FROM objs WHERE NOT internal OR sc IN ('information_schema', 'pg_catalog')
                GROUP BY ALL
            )
            SELECT s.database_name, s.schema_name, coalesce(t, 0), coalesce(v, 0), coalesce(f, 0),
                coalesce(i, 0), coalesce(c.s, 0)
            FROM duckdb_schemas() s LEFT JOIN counts c ON c.db = s.database_name AND c.sc = s.schema_name
            ORDER BY s.database_name <> ?, s.database_name = 'temp', s.database_name = 'system',
                s.database_name, s.schema_name <> 'main', s.schema_name",
        )?;
        let rows = st.query_map(params![cur_db], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                [
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                ],
            ))
        })?;
        let mut schemas = Vec::new();
        for row in rows {
            let (db, sc, n) = row?;
            let (name, system) = if db == "system" {
                if !SYSTEM_SCHEMAS.contains(&sc.as_str()) {
                    continue;
                }
                (sc.clone(), true)
            } else if db == "temp" {
                // Temporary objects belong to the connection that made them: the query connection lists
                // its own (see `temp.rs`).
                continue;
            } else if db == cur_db {
                (sc.clone(), SYSTEM_SCHEMAS.contains(&sc.as_str()))
            } else {
                (format!("{db}.{sc}"), SYSTEM_SCHEMAS.contains(&sc.as_str()))
            };
            let kinds =
                [ObjectKind::Table, ObjectKind::View, ObjectKind::Function, ObjectKind::Index, ObjectKind::Sequence];
            let counts = kinds.iter().zip(n).map(|(k, c)| (*k, Some(c.max(0) as u64))).collect();
            schemas.push(SchemaSummary { name, counts, system });
        }
        Ok(Catalog { schemas, default_schema: Some(cur_schema), flat: false })
    }

    pub(crate) fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        let place = self.resolve(req.schema.as_deref(), None)?;
        let system = place.db == "system";
        let filter = req.filter.clone().unwrap_or_default();
        let kind = req.kind.unwrap_or(ObjectKind::Table);
        let internal = if system { "" } else { "AND NOT internal" };
        let sql = match kind {
            ObjectKind::Table => format!(
                "SELECT table_name, NULL, NULL, estimated_size, comment FROM duckdb_tables()
                 WHERE database_name = ? AND schema_name = ? {internal} AND table_name ILIKE '%' || ? || '%'
                 ORDER BY table_name"
            ),
            ObjectKind::View => format!(
                "SELECT view_name, NULL, NULL, NULL, comment FROM duckdb_views()
                 WHERE database_name = ? AND schema_name = ? {internal} AND view_name ILIKE '%' || ? || '%'
                 ORDER BY view_name"
            ),
            ObjectKind::Function => format!(
                "SELECT function_name, NULL,
                    CASE WHEN function_type = 'table_macro' THEN 'table ' ELSE '' END
                        || '(' || array_to_string(parameters, ', ') || ')', NULL, comment
                 FROM duckdb_functions()
                 WHERE function_type IN ('macro', 'table_macro') AND database_name = ? AND schema_name = ?
                    {internal} AND function_name ILIKE '%' || ? || '%'
                 ORDER BY function_name"
            ),
            ObjectKind::Index => "SELECT index_name, table_name, expressions, NULL, comment FROM duckdb_indexes()
                 WHERE database_name = ? AND schema_name = ? AND index_name ILIKE '%' || ? || '%'
                 ORDER BY index_name"
                .to_string(),
            ObjectKind::Sequence => "SELECT sequence_name, NULL, NULL, NULL, comment FROM duckdb_sequences()
                 WHERE database_name = ? AND schema_name = ? AND sequence_name ILIKE '%' || ? || '%'
                 ORDER BY sequence_name"
                .to_string(),
            _ => return Ok(Vec::new()),
        };
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(params![place.db, place.schema, filter], |r| {
            Ok(ObjectSummary {
                kind: Some(kind),
                schema: req.schema.clone(),
                name: r.get(0)?,
                table: r.get(1)?,
                detail: r.get(2)?,
                row_estimate: r.get::<_, Option<i64>>(3)?.map(|n| n.max(0) as u64),
                comment: r.get(4)?,
            })
        })?;
        let mut out: Vec<ObjectSummary> = rows.collect::<Result<_, _>>()?;
        if let Some(limit) = req.limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    pub(crate) fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        let place = self.resolve(table.schema.as_deref(), table.catalog.as_deref())?;
        let (cur_db, _) = self.current()?;
        let p = params![place.db, place.schema, table.name];
        // Table or view, with its DDL and size.
        let found: Option<Found> = {
            let mut st = self.conn.prepare(
                "SELECT true, sql, estimated_size, comment, temporary FROM duckdb_tables()
                    WHERE database_name = ? AND schema_name = ? AND table_name = ?
                 UNION ALL
                 SELECT false, sql, NULL, comment, temporary FROM duckdb_views()
                    WHERE database_name = ? AND schema_name = ? AND view_name = ?",
            )?;
            let mut rows = st.query(params![place.db, place.schema, table.name, place.db, place.schema, table.name])?;
            match rows.next()? {
                Some(r) => Some((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                None => None,
            }
        };
        let Some((is_table, ddl, estimate, comment, temporary)) = found else {
            bail!("{} was not found", table.display());
        };

        // Constraints: primary key, unique, foreign keys.
        let mut primary_key = Vec::new();
        let mut indexes = Vec::new();
        let mut foreign_keys = Vec::new();
        {
            let mut st = self.conn.prepare(
                "SELECT constraint_type, constraint_name, array_to_string(constraint_column_names, chr(31)),
                    referenced_table, array_to_string(referenced_column_names, chr(31))
                 FROM duckdb_constraints()
                 WHERE database_name = ? AND schema_name = ? AND table_name = ?
                    AND constraint_type IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')
                 ORDER BY constraint_index",
            )?;
            let rows = st.query_map(p, |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (ctype, name, cols, ref_table, ref_cols) = row?;
                let cols = split_list(cols);
                let name = name.unwrap_or_default();
                match ctype.as_str() {
                    "PRIMARY KEY" => {
                        primary_key = cols.clone();
                        indexes.push(IndexInfo {
                            name,
                            columns: cols,
                            unique: true,
                            primary: true,
                            method: Some("art".into()),
                            definition: None,
                        });
                    }
                    "UNIQUE" => indexes.push(IndexInfo {
                        name,
                        columns: cols,
                        unique: true,
                        primary: false,
                        method: Some("art".into()),
                        definition: None,
                    }),
                    _ => foreign_keys.push(ForeignKeyInfo {
                        name,
                        columns: cols,
                        ref_table: TableRef {
                            catalog: (place.db != cur_db).then(|| place.db.clone()),
                            schema: Some(place.schema.clone()),
                            name: ref_table.unwrap_or_default(),
                        },
                        ref_columns: split_list(ref_cols),
                        on_update: None,
                        on_delete: None,
                    }),
                }
            }
        }

        // Columns.
        let mut columns = Vec::new();
        {
            let mut st = self.conn.prepare(
                "SELECT column_name, data_type, is_nullable, column_default, comment FROM duckdb_columns()
                 WHERE database_name = ? AND schema_name = ? AND table_name = ? ORDER BY column_index",
            )?;
            let rows = st.query_map(p, |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (name, data_type, nullable, default, comment) = row?;
                let pk = primary_key.iter().position(|k| *k == name).map(|i| i as u32 + 1);
                let generated =
                    is_table && default.is_some() && is_generated(ddl.as_deref().unwrap_or(""), &name, &data_type);
                columns.push(ColumnInfo {
                    kind: ValueKind::from_type_name(&data_type).min_other(&data_type),
                    name,
                    data_type,
                    nullable,
                    default: if generated { None } else { default.clone() },
                    pk,
                    extra: generated.then(|| format!("generated always as {}", default.unwrap_or_default())),
                    read_only: generated,
                    comment,
                });
            }
        }

        // Indexes made with CREATE INDEX.
        {
            let mut st = self.conn.prepare(
                "SELECT index_name, is_unique, is_primary, expressions, sql FROM duckdb_indexes()
                 WHERE database_name = ? AND schema_name = ? AND table_name = ? ORDER BY index_name",
            )?;
            let rows = st.query_map(p, |r| {
                Ok(IndexInfo {
                    name: r.get(0)?,
                    unique: r.get(1)?,
                    primary: r.get(2)?,
                    columns: parse_expressions(&r.get::<_, Option<String>>(3)?.unwrap_or_default()),
                    method: Some("art".into()),
                    definition: r.get(4)?,
                })
            })?;
            for row in rows {
                indexes.push(row?);
            }
        }

        let mut extra = Vec::new();
        if place.db != cur_db {
            extra.push(("Database".to_string(), place.db.clone()));
        }
        if temporary {
            extra.push(("Temporary".to_string(), "yes".to_string()));
        }
        if let Some(n) = estimate {
            extra.push(("Estimated rows".to_string(), sag_core::format::group_digits(n.max(0) as u64)));
        }
        Ok(TableDetails {
            table: TableRef {
                catalog: (place.db != cur_db && place.db != "system").then(|| place.db.clone()),
                schema: Some(place.schema.clone()),
                name: table.name.clone(),
            },
            kind: Some(if is_table { ObjectKind::Table } else { ObjectKind::View }),
            columns,
            primary_key,
            rowid: is_table.then(|| "rowid".to_string()),
            indexes,
            foreign_keys,
            triggers: Vec::new(),
            ddl,
            row_estimate: estimate.map(|n| n.max(0) as u64),
            comment,
            extra,
        })
    }

    pub(crate) fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        let place = self.resolve(obj.schema.as_deref(), None)?;
        let p = params![place.db, place.schema, obj.name];
        let one = |sql: &str| -> anyhow::Result<Option<String>> {
            let mut st = self.conn.prepare(sql)?;
            let mut rows = st.query(p)?;
            Ok(match rows.next()? {
                Some(r) => r.get(0)?,
                None => None,
            })
        };
        match obj.kind.unwrap_or(ObjectKind::Other) {
            ObjectKind::View => {
                one("SELECT sql FROM duckdb_views() WHERE database_name = ? AND schema_name = ? AND view_name = ?")
            }
            ObjectKind::Table => {
                one("SELECT sql FROM duckdb_tables() WHERE database_name = ? AND schema_name = ? AND table_name = ?")
            }
            ObjectKind::Index => {
                one("SELECT sql FROM duckdb_indexes() WHERE database_name = ? AND schema_name = ? AND index_name = ?")
            }
            ObjectKind::Sequence => one(
                "SELECT sql FROM duckdb_sequences() WHERE database_name = ? AND schema_name = ? AND sequence_name = ?",
            ),
            ObjectKind::Function => {
                let mut st = self.conn.prepare(
                    "SELECT function_type, array_to_string(parameters, ', '), macro_definition FROM duckdb_functions()
                     WHERE function_type IN ('macro', 'table_macro') AND database_name = ? AND schema_name = ?
                        AND function_name = ?",
                )?;
                let rows = st.query_map(p, |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (ftype, params, body) = row?;
                    let params = params.unwrap_or_default();
                    // Overloads: the sidebar's detail is `(a, b)` or `table (a, b)`.
                    if let Some(d) = &obj.detail
                        && !d.ends_with(&format!("({params})"))
                    {
                        continue;
                    }
                    let name = Dialect::DuckDb.qualified(&TableRef::new(Some(&place.schema), obj.name.clone()));
                    let table = if ftype == "table_macro" { "TABLE " } else { "" };
                    out.push(format!("CREATE MACRO {name}({params}) AS {table}{};", body.unwrap_or_default()));
                }
                Ok(if out.is_empty() { None } else { Some(out.join("\n\n")) })
            }
            _ => Ok(None),
        }
    }
}

/// Whether `column` is declared `GENERATED ALWAYS AS` in a table's DDL.
fn is_generated(ddl: &str, column: &str, data_type: &str) -> bool {
    let up = ddl.to_ascii_uppercase();
    let ty = data_type.to_ascii_uppercase();
    [Dialect::DuckDb.ident(column), Dialect::DuckDb.quote_ident(column)].iter().any(|name| {
        let needle = format!("{} {} GENERATED ALWAYS AS", name.to_ascii_uppercase(), ty);
        up.match_indices(&needle).any(|(i, _)| {
            // Preceded by `(` or `, ` so `xg INTEGER ...` does not match column `g`.
            let before = up[..i].trim_end();
            before.ends_with('(') || before.ends_with(',')
        })
    })
}

/// Classifies DuckDB type names the core table misses (`INTEGER[]`, `STRUCT(...)`, `MAP(...)`).
trait KindFix {
    fn min_other(self, type_name: &str) -> ValueKind;
}

impl KindFix for ValueKind {
    fn min_other(self, type_name: &str) -> ValueKind {
        let t = type_name.trim().to_ascii_uppercase();
        if t.ends_with(']') || t.starts_with("STRUCT") || t.starts_with("MAP") || t.starts_with("UNION") {
            ValueKind::Other
        } else if t == "JSON" {
            ValueKind::Json
        } else if t.starts_with("ENUM") || t == "BIT" {
            ValueKind::Text
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_index_expressions() {
        assert_eq!(parse_expressions("[pid]"), vec!["pid"]);
        assert_eq!(parse_expressions("[a, \"b c\"]"), vec!["a", "b c"]);
    }

    #[test]
    fn detects_generated_columns() {
        let ddl =
            "CREATE TABLE p(id INTEGER PRIMARY KEY, \"name\" VARCHAR UNIQUE, g INTEGER GENERATED ALWAYS AS((id * 2)));";
        assert!(is_generated(ddl, "g", "INTEGER"));
        assert!(!is_generated(ddl, "id", "INTEGER"));
    }
}
