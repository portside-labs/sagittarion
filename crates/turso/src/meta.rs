//! Catalog and table metadata, read from `sqlite_master` and the table-valued pragma functions. Every call
//! sends its queries in one pipeline request on a fresh stream.

use std::collections::BTreeMap;

use sag_core::{
    Catalog, ColumnInfo, DbError, ForeignKeyInfo, IndexInfo, ListRequest, ObjectKind, ObjectRef, ObjectSummary,
    SchemaSummary, TableDetails, TableRef, TriggerInfo, Value, ValueKind,
};

use crate::TursoDriver;
use crate::hrana::{Arg, Stmt, kind_for_decltype};

/// Rows of a metadata query.
#[derive(Debug, Default)]
pub struct Rows {
    pub cols: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl Rows {
    fn idx(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.eq_ignore_ascii_case(name))
    }

    fn get<'a>(&self, row: &'a [Value], name: &str) -> Option<&'a Value> {
        self.idx(name).and_then(|i| row.get(i)).filter(|v| !v.is_null())
    }

    fn str(&self, row: &[Value], name: &str) -> Option<String> {
        self.get(row, name).map(|v| v.to_plain())
    }

    fn int(&self, row: &[Value], name: &str) -> i64 {
        self.get(row, name).and_then(sag_core::value_i64).unwrap_or(0)
    }
}

/// Internal tables (`sqlite_sequence`, `sqlite_stat1`, auto indexes) stay out of the sidebar.
const NOT_INTERNAL: &str = r"name NOT LIKE 'sqlite\_%' ESCAPE '\'";

fn kind_type(kind: ObjectKind) -> Option<&'static str> {
    match kind {
        ObjectKind::Table => Some("table"),
        ObjectKind::View => Some("view"),
        ObjectKind::Index => Some("index"),
        ObjectKind::Trigger => Some("trigger"),
        _ => None,
    }
}

pub async fn catalog(d: &TursoDriver) -> anyhow::Result<Catalog> {
    let sql = format!("SELECT type, COUNT(*) AS n FROM sqlite_master WHERE {NOT_INTERNAL} GROUP BY type");
    let rows = d.query(Stmt::new(&sql)).await?;
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for r in &rows.rows {
        if let Some(t) = rows.str(r, "type") {
            counts.insert(t, rows.int(r, "n").max(0) as u64);
        }
    }
    let n = |t: &str| Some(counts.get(t).copied().unwrap_or(0));
    Ok(Catalog {
        schemas: vec![SchemaSummary {
            name: "main".into(),
            counts: vec![
                (ObjectKind::Table, n("table")),
                (ObjectKind::View, n("view")),
                (ObjectKind::Index, n("index")),
                (ObjectKind::Trigger, n("trigger")),
            ],
            system: false,
        }],
        default_schema: Some("main".into()),
        flat: true,
    })
}

pub async fn list_objects(d: &TursoDriver, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    let Some(ty) = req.kind.and_then(kind_type) else { return Ok(Vec::new()) };
    let filter = req.filter.as_deref().map(str::trim).filter(|f| !f.is_empty());
    let mut sql = format!("SELECT name, tbl_name FROM sqlite_master WHERE type = ?1 AND {NOT_INTERNAL}");
    let mut args = vec![Arg::Text { value: ty }];
    if let Some(f) = filter {
        sql.push_str(" AND instr(lower(name), lower(?2)) > 0");
        args.push(Arg::Text { value: f });
    }
    sql.push_str(" ORDER BY name");
    if let Some(l) = req.limit {
        sql.push_str(&format!(" LIMIT {l}"));
    }
    let rows = d.query(Stmt::with_args(&sql, args)).await?;
    let kind = req.kind.unwrap_or(ObjectKind::Table);
    Ok(rows
        .rows
        .iter()
        .map(|r| {
            let mut o = ObjectSummary::new(kind, None, rows.str(r, "name").unwrap_or_default());
            if matches!(kind, ObjectKind::Index | ObjectKind::Trigger) {
                o.table = rows.str(r, "tbl_name");
            }
            o
        })
        .collect())
}

pub async fn definition(d: &TursoDriver, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
    let mut sql = "SELECT sql FROM sqlite_master WHERE name = ?1".to_string();
    let mut args = vec![Arg::Text { value: &obj.name }];
    if let Some(ty) = obj.kind.and_then(kind_type) {
        sql.push_str(" AND type = ?2");
        args.push(Arg::Text { value: ty });
    }
    let rows = d.query(Stmt::with_args(&sql, args)).await?;
    Ok(rows.rows.first().and_then(|r| rows.str(r, "sql")).map(|s| format!("{s};")))
}

pub async fn table_details(d: &TursoDriver, table: &TableRef) -> anyhow::Result<TableDetails> {
    let t = table.name.as_str();
    let a = || vec![Arg::Text { value: t }];
    let stmts = vec![
        Stmt::with_args("SELECT type, sql FROM sqlite_master WHERE name = ?1 AND type IN ('table', 'view')", a()),
        Stmt::with_args(
            "SELECT cid, name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?1) ORDER BY cid",
            a(),
        ),
        Stmt::with_args(
            "SELECT il.name AS idx, il.\"unique\" AS uniq, il.origin AS origin, il.partial AS partial, \
             ii.name AS col, s.sql AS sql \
             FROM pragma_index_list(?1) il \
             LEFT JOIN pragma_index_info(il.name) ii \
             LEFT JOIN sqlite_master s ON s.type = 'index' AND s.name = il.name \
             ORDER BY il.seq, ii.seqno",
            a(),
        ),
        Stmt::with_args(
            "SELECT id, seq, \"table\" AS ref, \"from\" AS col, \"to\" AS ref_col, on_update, on_delete \
             FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
            a(),
        ),
        Stmt::with_args(
            "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY name",
            a(),
        ),
        // Fails harmlessly when ANALYZE never ran.
        Stmt::with_args("SELECT stat FROM sqlite_stat1 WHERE tbl = ?1 ORDER BY idx IS NOT NULL LIMIT 1", a()),
    ];
    let mut results = d.run_fresh(stmts).await?.into_iter();
    let mut next = |what: &str| -> anyhow::Result<Rows> {
        match results.next() {
            Some(Ok(r)) => Ok(r),
            Some(Err(e)) => Err(DbError::new(format!("{what}: {}", e.message)).into()),
            None => anyhow::bail!("{what}: no result"),
        }
    };
    let master = next("sqlite_master")?;
    let Some(mrow) = master.rows.first() else {
        anyhow::bail!("No table or view named {t}");
    };
    let is_view = master.str(mrow, "type").as_deref() == Some("view");
    let ddl = master.str(mrow, "sql");
    let xinfo = next("table_xinfo")?;
    let indexes = next("index_list")?;
    let fks = next("foreign_key_list")?;
    let triggers = next("triggers")?;
    let stat = next("sqlite_stat1").unwrap_or_default();

    let upper_ddl = ddl.as_deref().unwrap_or("").to_ascii_uppercase();
    let autoincrement = upper_ddl.contains("AUTOINCREMENT");
    let without_rowid = upper_ddl.replace(char::is_whitespace, "").contains("WITHOUTROWID");

    let mut columns = Vec::new();
    for r in &xinfo.rows {
        let hidden = xinfo.int(r, "hidden");
        if hidden == 1 {
            // Hidden column of a virtual table.
            continue;
        }
        let data_type = xinfo.str(r, "type").unwrap_or_default();
        let pk = xinfo.int(r, "pk");
        let mut c = ColumnInfo {
            name: xinfo.str(r, "name").unwrap_or_default(),
            kind: kind_for_decltype(&data_type).unwrap_or_else(|| ValueKind::from_type_name(&data_type)),
            nullable: xinfo.int(r, "notnull") == 0,
            default: xinfo.str(r, "dflt_value"),
            pk: (pk > 0).then_some(pk as u32),
            data_type,
            ..Default::default()
        };
        if hidden == 2 || hidden == 3 {
            c.read_only = true;
            c.extra = Some(if hidden == 2 { "generated (virtual)" } else { "generated (stored)" }.into());
        }
        columns.push(c);
    }
    let mut pk: Vec<(u32, String)> = columns.iter().filter_map(|c| c.pk.map(|p| (p, c.name.clone()))).collect();
    pk.sort();
    let primary_key: Vec<String> = pk.into_iter().map(|(_, n)| n).collect();
    if autoincrement
        && primary_key.len() == 1
        && let Some(c) = columns.iter_mut().find(|c| c.name == primary_key[0])
    {
        c.extra = Some("autoincrement".into());
    }

    let mut index_list: Vec<IndexInfo> = Vec::new();
    let mut ddl_extra: Vec<String> = Vec::new();
    for r in &indexes.rows {
        let name = indexes.str(r, "idx").unwrap_or_default();
        let col = indexes.str(r, "col").unwrap_or_else(|| "<expression>".into());
        match index_list.iter_mut().find(|i| i.name == name) {
            Some(i) => i.columns.push(col),
            None => {
                let sql = indexes.str(r, "sql");
                if let Some(s) = &sql {
                    ddl_extra.push(format!("{s};"));
                }
                index_list.push(IndexInfo {
                    name,
                    columns: vec![col],
                    unique: indexes.int(r, "uniq") != 0,
                    primary: indexes.str(r, "origin").as_deref() == Some("pk"),
                    method: (indexes.int(r, "partial") != 0).then(|| "partial".to_string()),
                    definition: sql,
                });
            }
        }
    }

    let mut foreign_keys: Vec<(i64, ForeignKeyInfo)> = Vec::new();
    for r in &fks.rows {
        let id = fks.int(r, "id");
        let col = fks.str(r, "col").unwrap_or_default();
        let ref_col = fks.str(r, "ref_col");
        match foreign_keys.iter_mut().find(|(i, _)| *i == id) {
            Some((_, fk)) => {
                fk.columns.push(col);
                if let Some(rc) = ref_col {
                    fk.ref_columns.push(rc);
                }
            }
            None => foreign_keys.push((
                id,
                ForeignKeyInfo {
                    name: format!("fk_{t}_{id}"),
                    columns: vec![col],
                    ref_table: TableRef::bare(fks.str(r, "ref").unwrap_or_default()),
                    // NULL `to`: the reference is the parent's primary key.
                    ref_columns: ref_col.into_iter().collect(),
                    on_update: fks.str(r, "on_update").filter(|s| s != "NO ACTION"),
                    on_delete: fks.str(r, "on_delete").filter(|s| s != "NO ACTION"),
                },
            )),
        }
    }

    let mut trigger_list = Vec::new();
    for r in &triggers.rows {
        let sql = triggers.str(r, "sql");
        if let Some(s) = &sql {
            ddl_extra.push(format!("{s};"));
        }
        trigger_list.push(TriggerInfo {
            name: triggers.str(r, "name").unwrap_or_default(),
            timing: sql.as_deref().and_then(trigger_timing),
            definition: sql,
        });
    }

    let row_estimate = stat
        .rows
        .first()
        .and_then(|r| stat.str(r, "stat"))
        .and_then(|s| s.split_whitespace().next().and_then(|n| n.parse().ok()));

    let rowid = if !is_view && primary_key.is_empty() && !without_rowid {
        ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|alias| !columns.iter().any(|c| c.name.eq_ignore_ascii_case(alias)))
            .map(str::to_string)
    } else {
        None
    };

    let ddl = ddl.map(|d| {
        let mut s = format!("{d};");
        for x in &ddl_extra {
            s.push_str("\n\n");
            s.push_str(x);
        }
        s
    });

    Ok(TableDetails {
        table: TableRef { catalog: None, schema: None, name: t.to_string() },
        kind: Some(if is_view { ObjectKind::View } else { ObjectKind::Table }),
        columns,
        primary_key,
        rowid,
        indexes: index_list,
        foreign_keys: foreign_keys.into_iter().map(|(_, f)| f).collect(),
        triggers: trigger_list,
        ddl,
        row_estimate,
        comment: None,
        extra: if without_rowid { vec![("Storage".into(), "WITHOUT ROWID".into())] } else { Vec::new() },
    })
}

/// `BEFORE UPDATE OF a ON t` → `BEFORE UPDATE OF a`.
pub fn trigger_timing(sql: &str) -> Option<String> {
    let words: Vec<&str> = sql.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()).collect();
    let start = words.iter().position(|w| {
        let u = w.to_ascii_uppercase();
        u == "BEFORE" || u == "AFTER" || u == "INSTEAD"
    });
    let start = match start {
        Some(s) => s,
        // No timing word: SQLite's default is BEFORE; find the event.
        None => words.iter().position(|w| matches!(w.to_ascii_uppercase().as_str(), "INSERT" | "UPDATE" | "DELETE"))?,
    };
    let mut out: Vec<String> = Vec::new();
    for w in &words[start..] {
        if w.eq_ignore_ascii_case("ON") {
            break;
        }
        out.push(if out.len() < 3 { w.to_ascii_uppercase() } else { w.to_string() });
    }
    let s = out.join(" ");
    if s.is_empty() { None } else { Some(s) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_timings() {
        assert_eq!(
            trigger_timing("CREATE TRIGGER t1 AFTER INSERT ON t BEGIN SELECT 1; END").as_deref(),
            Some("AFTER INSERT")
        );
        assert_eq!(
            trigger_timing("create trigger t1 before update of a, b on t begin select 1; end").as_deref(),
            Some("BEFORE UPDATE OF a b")
        );
        assert_eq!(
            trigger_timing("CREATE TRIGGER v1 INSTEAD OF DELETE ON v BEGIN SELECT 1; END").as_deref(),
            Some("INSTEAD OF DELETE")
        );
        assert_eq!(trigger_timing("CREATE TRIGGER x DELETE ON t BEGIN SELECT 1; END").as_deref(), Some("DELETE"));
    }
}
