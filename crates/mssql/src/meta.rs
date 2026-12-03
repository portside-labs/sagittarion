//! Sidebar metadata from the catalog views, on the metadata connection.

use std::collections::BTreeMap;

use sag_core::{
    Catalog, ColumnInfo, Dialect, ForeignKeyInfo, IndexInfo, ListRequest, ObjectKind, ObjectRef, ObjectSummary,
    SchemaSummary, TableDetails, TableRef, TriggerInfo, Value,
};

use crate::conn::Conn;
use crate::{MssqlDriver, collect_sets, convert};

const D: Dialect = Dialect::TSql;

/// Session settings for the metadata connection: never wait long on locks held by the user's open
/// transaction, and do not take shared locks.
pub(crate) async fn prepare(c: &mut Conn) {
    let _ = collect_sets(c, "SET LOCK_TIMEOUT 10000; SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED;").await;
}

fn text(row: &[Value], i: usize) -> Option<String> {
    row.get(i).and_then(sag_core::value_string)
}

fn int(row: &[Value], i: usize) -> Option<i64> {
    match row.get(i) {
        Some(Value::Int(n)) => Some(*n),
        Some(Value::Bool(b)) => Some(*b as i64),
        Some(Value::Text(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

fn flag(row: &[Value], i: usize) -> bool {
    int(row, i).unwrap_or(0) != 0
}

fn lit(s: &str) -> String {
    D.string_literal(s)
}

fn q(s: &str) -> String {
    D.quote_ident(s)
}

/// Built-in schemas: `sys`, `INFORMATION_SCHEMA`, `guest` and the fixed database role schemas.
pub fn is_system_schema(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "sys" | "information_schema" | "guest")
        || name.to_ascii_lowercase().starts_with("db_")
}

/// `o.type` codes per sidebar group.
fn type_codes(kind: ObjectKind) -> Option<&'static str> {
    Some(match kind {
        ObjectKind::Table => "'U'",
        ObjectKind::View => "'V'",
        ObjectKind::Procedure => "'P','PC','X','RF'",
        ObjectKind::Function => "'FN','IF','TF','FS','FT','AF'",
        ObjectKind::Trigger => "'TR','TA'",
        ObjectKind::Sequence => "'SO'",
        _ => return None,
    })
}

/// Objects that are part of the product are hidden, except in the system schemas where they are the point.
const USER_OBJECTS: &str = "(o.is_ms_shipped = 0 OR s.name IN (N'sys', N'INFORMATION_SCHEMA'))";

pub(crate) async fn catalog(d: &MssqlDriver) -> anyhow::Result<Catalog> {
    let sql = format!(
        "SELECT s.name,
            SUM(CASE WHEN o.type = 'U' THEN 1 ELSE 0 END),
            SUM(CASE WHEN o.type = 'V' THEN 1 ELSE 0 END),
            SUM(CASE WHEN o.type IN ({p}) THEN 1 ELSE 0 END),
            SUM(CASE WHEN o.type IN ({f}) THEN 1 ELSE 0 END),
            SUM(CASE WHEN o.type IN ({t}) THEN 1 ELSE 0 END),
            SUM(CASE WHEN o.type = 'SO' THEN 1 ELSE 0 END)
         FROM sys.schemas s
         LEFT JOIN sys.all_objects o ON o.schema_id = s.schema_id AND {USER_OBJECTS}
         GROUP BY s.name
         ORDER BY s.name;
         SELECT SCHEMA_NAME();",
        p = type_codes(ObjectKind::Procedure).unwrap_or_default(),
        f = type_codes(ObjectKind::Function).unwrap_or_default(),
        t = type_codes(ObjectKind::Trigger).unwrap_or_default(),
    );
    let sets = d.meta_sets(None, &sql).await?;
    let kinds = [
        ObjectKind::Table,
        ObjectKind::View,
        ObjectKind::Procedure,
        ObjectKind::Function,
        ObjectKind::Trigger,
        ObjectKind::Sequence,
    ];
    let mut schemas = Vec::new();
    for row in sets.first().map(Vec::as_slice).unwrap_or_default() {
        let Some(name) = text(row, 0) else { continue };
        let counts = kinds.iter().enumerate().map(|(i, k)| (*k, Some(int(row, i + 1).unwrap_or(0) as u64))).collect();
        schemas.push(SchemaSummary { system: is_system_schema(&name), name, counts });
    }
    let default_schema = sets
        .get(1)
        .and_then(|s| s.first())
        .and_then(|r| text(r, 0))
        .or_else(|| d.default_schema())
        .or(Some("dbo".into()));
    Ok(Catalog { schemas, default_schema, flat: false })
}

pub(crate) async fn list_objects(d: &MssqlDriver, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    let kind = req.kind.unwrap_or(ObjectKind::Table);
    let schema = req.schema.clone().or_else(|| d.default_schema()).unwrap_or_else(|| "dbo".into());
    let top = req.limit.map(|n| format!("TOP ({n}) ")).unwrap_or_default();
    let filter = req.filter.as_deref().map(str::trim).filter(|f| !f.is_empty());
    let name_filter = |col: &str| match filter {
        Some(f) => format!(" AND CHARINDEX(LOWER({}), LOWER({col})) > 0", lit(f)),
        None => String::new(),
    };
    let sql = match kind {
        ObjectKind::Index => format!(
            "SELECT {top}i.name, o.name, NULL, i.type_desc
             FROM sys.indexes i
             JOIN sys.all_objects o ON o.object_id = i.object_id
             JOIN sys.schemas s ON s.schema_id = o.schema_id
             WHERE s.name = {schema} AND o.type IN ('U', 'V') AND i.type > 0 AND i.name IS NOT NULL
               AND {USER_OBJECTS}{f}
             ORDER BY i.name",
            schema = lit(&schema),
            f = name_filter("i.name"),
        ),
        ObjectKind::Type => format!(
            "SELECT {top}t.name, NULL, NULL, CASE WHEN t.is_table_type = 1 THEN 'table type' ELSE TYPE_NAME(t.system_type_id) END
             FROM sys.types t JOIN sys.schemas s ON s.schema_id = t.schema_id
             WHERE t.is_user_defined = 1 AND s.name = {schema}{f}
             ORDER BY t.name",
            schema = lit(&schema),
            f = name_filter("t.name"),
        ),
        _ => {
            let Some(codes) = type_codes(kind) else { return Ok(Vec::new()) };
            let rows = if kind == ObjectKind::Table {
                "(SELECT SUM(p.rows) FROM sys.partitions p WHERE p.object_id = o.object_id AND p.index_id IN (0, 1))"
            } else {
                "NULL"
            };
            format!(
                "SELECT {top}o.name, OBJECT_NAME(o.parent_object_id), {rows},
                    CASE o.type WHEN 'FN' THEN 'scalar' WHEN 'FS' THEN 'scalar' WHEN 'IF' THEN 'inline table'
                        WHEN 'TF' THEN 'table' WHEN 'FT' THEN 'table' WHEN 'AF' THEN 'aggregate' END
                 FROM sys.all_objects o JOIN sys.schemas s ON s.schema_id = o.schema_id
                 WHERE s.name = {schema} AND o.type IN ({codes}) AND {USER_OBJECTS}{f}
                 ORDER BY o.name",
                schema = lit(&schema),
                f = name_filter("o.name"),
            )
        }
    };
    let sets = d.meta_sets(None, &sql).await?;
    let mut out = Vec::new();
    for row in sets.into_iter().next().unwrap_or_default() {
        let Some(name) = text(&row, 0) else { continue };
        let mut o = ObjectSummary::new(kind, Some(&schema), name);
        if matches!(kind, ObjectKind::Trigger | ObjectKind::Index) {
            o.table = text(&row, 1);
        }
        o.row_estimate = int(&row, 2).map(|n| n.max(0) as u64);
        o.detail = text(&row, 3);
        out.push(o);
    }
    Ok(out)
}

/// `N'[schema].[name]'` for OBJECT_ID.
fn object_name_literal(schema: Option<&str>, name: &str) -> String {
    match schema.filter(|s| !s.is_empty()) {
        Some(s) => lit(&format!("{}.{}", q(s), q(name))),
        None => lit(&q(name)),
    }
}

fn referential_action(desc: Option<String>) -> Option<String> {
    desc.map(|d| d.replace('_', " "))
}

pub(crate) async fn table_details(d: &MssqlDriver, table: &TableRef) -> anyhow::Result<TableDetails> {
    let db = table.catalog.as_deref().filter(|c| !c.is_empty());
    let sql = format!(
        "DECLARE @id int = OBJECT_ID({obj});
         SELECT o.type, CAST(ep.value AS nvarchar(4000)), OBJECT_DEFINITION(@id), s.name, o.name
           FROM sys.all_objects o JOIN sys.schemas s ON s.schema_id = o.schema_id
           LEFT JOIN sys.extended_properties ep
             ON ep.class = 1 AND ep.major_id = o.object_id AND ep.minor_id = 0 AND ep.name = N'MS_Description'
          WHERE o.object_id = @id;
         SELECT c.name, TYPE_NAME(c.user_type_id), TYPE_NAME(c.system_type_id), c.max_length, c.precision, c.scale,
                c.is_nullable, c.is_identity, c.is_computed, dc.definition, cc.definition, cc.is_persisted,
                CAST(ic.seed_value AS nvarchar(40)), CAST(ic.increment_value AS nvarchar(40)),
                COLUMNPROPERTY(c.object_id, c.name, 'GeneratedAlwaysType'), CAST(ep.value AS nvarchar(4000)),
                c.is_rowguidcol
           FROM sys.all_columns c
           LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id
           LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
           LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id
           LEFT JOIN sys.extended_properties ep
             ON ep.class = 1 AND ep.major_id = c.object_id AND ep.minor_id = c.column_id AND ep.name = N'MS_Description'
          WHERE c.object_id = @id
          ORDER BY c.column_id;
         SELECT i.name, i.is_unique, i.is_primary_key, i.type_desc, c.name, ic.is_descending_key, ic.is_included_column,
                i.filter_definition, i.is_unique_constraint
           FROM sys.indexes i
           JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
           JOIN sys.all_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
          WHERE i.object_id = @id AND i.type > 0
          ORDER BY i.index_id, ic.is_included_column, ic.key_ordinal, ic.index_column_id;
         SELECT fk.name, pc.name, rs.name, ro.name, rc.name, fk.update_referential_action_desc,
                fk.delete_referential_action_desc
           FROM sys.foreign_keys fk
           JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
           JOIN sys.all_columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id
           JOIN sys.all_objects ro ON ro.object_id = fkc.referenced_object_id
           JOIN sys.schemas rs ON rs.schema_id = ro.schema_id
           JOIN sys.all_columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id
          WHERE fk.parent_object_id = @id
          ORDER BY fk.name, fkc.constraint_column_id;
         SELECT t.name, t.is_instead_of_trigger, te.type_desc, OBJECT_DEFINITION(t.object_id), t.is_disabled
           FROM sys.triggers t LEFT JOIN sys.trigger_events te ON te.object_id = t.object_id
          WHERE t.parent_id = @id
          ORDER BY t.name, te.type;
         SELECT SUM(p.rows) FROM sys.partitions p WHERE p.object_id = @id AND p.index_id IN (0, 1);
         SELECT cc.name, cc.definition FROM sys.check_constraints cc WHERE cc.parent_object_id = @id ORDER BY cc.name;",
        obj = object_name_literal(table.schema.as_deref(), &table.name),
    );
    let sets = d.meta_sets(db, &sql).await?;
    let set = |i: usize| sets.get(i).map(Vec::as_slice).unwrap_or_default();
    let Some(obj) = set(0).first() else {
        anyhow::bail!("Table {} not found", table.display());
    };
    let ty = text(obj, 0).unwrap_or_default();
    let kind = match ty.trim() {
        "V" => ObjectKind::View,
        _ => ObjectKind::Table,
    };
    let schema = text(obj, 3).or_else(|| table.schema.clone());
    let name = text(obj, 4).unwrap_or_else(|| table.name.clone());
    let tref = TableRef { catalog: table.catalog.clone(), schema: schema.clone(), name: name.clone() };

    // Indexes, grouped (rows are ordered by index, keys before included columns).
    struct Idx {
        info: IndexInfo,
        desc: Vec<bool>,
        include: Vec<String>,
        filter: Option<String>,
        constraint: bool,
    }
    let mut indexes: Vec<Idx> = Vec::new();
    for r in set(2) {
        let Some(iname) = text(r, 0) else { continue };
        if indexes.last().is_none_or(|i| i.info.name != iname) {
            indexes.push(Idx {
                info: IndexInfo {
                    name: iname,
                    unique: flag(r, 1),
                    primary: flag(r, 2),
                    method: text(r, 3).map(|m| m.to_ascii_lowercase().replace('_', " ")),
                    ..Default::default()
                },
                desc: Vec::new(),
                include: Vec::new(),
                filter: text(r, 7),
                constraint: flag(r, 2) || flag(r, 8),
            });
        }
        let idx = indexes.last_mut().expect("index");
        let col = text(r, 4).unwrap_or_default();
        if flag(r, 6) {
            idx.include.push(col);
        } else {
            idx.info.columns.push(col);
            idx.desc.push(flag(r, 5));
        }
    }
    let quoted_table = match &schema {
        Some(s) => format!("{}.{}", q(s), q(&name)),
        None => q(&name),
    };
    let key_list = |idx: &Idx| {
        idx.info
            .columns
            .iter()
            .zip(&idx.desc)
            .map(|(c, desc)| format!("{} {}", q(c), if *desc { "DESC" } else { "ASC" }))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let clustered = |idx: &Idx| idx.info.method.as_deref().unwrap_or("").to_ascii_uppercase();
    for idx in &mut indexes {
        let def = if idx.constraint {
            format!(
                "ALTER TABLE {quoted_table} ADD CONSTRAINT {} {} {} ({})",
                q(&idx.info.name),
                if idx.info.primary { "PRIMARY KEY" } else { "UNIQUE" },
                clustered(idx),
                key_list(idx)
            )
        } else if idx.info.method.as_deref().is_some_and(|m| m.contains("columnstore")) {
            let cols = idx.info.columns.iter().chain(&idx.include).map(|c| q(c)).collect::<Vec<_>>();
            let m = clustered(idx);
            if m.starts_with("CLUSTERED") {
                format!("CREATE {m} INDEX {} ON {quoted_table}", q(&idx.info.name))
            } else {
                format!("CREATE {m} INDEX {} ON {quoted_table} ({})", q(&idx.info.name), cols.join(", "))
            }
        } else {
            let mut s = format!(
                "CREATE {}{} INDEX {} ON {quoted_table} ({})",
                if idx.info.unique { "UNIQUE " } else { "" },
                clustered(idx),
                q(&idx.info.name),
                key_list(idx)
            );
            if !idx.include.is_empty() {
                s.push_str(&format!(" INCLUDE ({})", idx.include.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")));
            }
            if let Some(f) = &idx.filter {
                s.push_str(&format!(" WHERE {f}"));
            }
            s
        };
        idx.info.definition = Some(def);
    }
    let primary_key: Vec<String> =
        indexes.iter().find(|i| i.info.primary).map(|i| i.info.columns.clone()).unwrap_or_default();

    // Columns.
    let mut columns = Vec::new();
    let mut ddl_cols = Vec::new();
    for r in set(1) {
        let Some(cname) = text(r, 0) else { continue };
        let user_type = text(r, 1).unwrap_or_default();
        let sys_type = text(r, 2).unwrap_or_default();
        let data_type = convert::type_display(
            &user_type,
            &sys_type,
            int(r, 3).unwrap_or(0),
            int(r, 4).unwrap_or(0),
            int(r, 5).unwrap_or(0),
        );
        let nullable = flag(r, 6);
        let identity = flag(r, 7);
        let computed = flag(r, 8);
        let default = text(r, 9);
        let computed_def = text(r, 10);
        let persisted = flag(r, 11);
        let generated = int(r, 14).unwrap_or(0);
        let rowversion = matches!(sys_type.to_ascii_lowercase().as_str(), "timestamp" | "rowversion");
        let mut extra = Vec::new();
        if identity {
            extra.push(format!(
                "identity({},{})",
                text(r, 12).unwrap_or("1".into()),
                text(r, 13).unwrap_or("1".into())
            ));
        }
        if computed {
            extra.push(if persisted { "persisted computed".to_string() } else { "computed".to_string() });
        }
        match generated {
            1 | 7 | 9 | 11 => extra.push("generated always as row start".into()),
            2 | 8 | 10 | 12 => extra.push("generated always as row end".into()),
            0 => {}
            _ => extra.push("generated always".into()),
        }
        if flag(r, 16) {
            extra.push("rowguidcol".into());
        }
        let pk = primary_key.iter().position(|p| p == &cname).map(|p| p as u32 + 1);
        // DDL line.
        let mut line = if computed {
            format!(
                "    {} AS {}{}",
                q(&cname),
                computed_def.clone().unwrap_or_default(),
                if persisted { " PERSISTED" } else { "" }
            )
        } else {
            let mut l = format!("    {} {}", q(&cname), data_type);
            if identity {
                l.push_str(&format!(
                    " IDENTITY({},{})",
                    text(r, 12).unwrap_or("1".into()),
                    text(r, 13).unwrap_or("1".into())
                ));
            }
            l.push_str(if nullable { " NULL" } else { " NOT NULL" });
            if let Some(def) = &default {
                l.push_str(&format!(" DEFAULT {def}"));
            }
            l
        };
        if flag(r, 16) {
            line.push_str(" ROWGUIDCOL");
        }
        ddl_cols.push(line);
        columns.push(ColumnInfo {
            kind: convert::kind_for_type(&sys_type),
            name: cname,
            data_type,
            nullable,
            default,
            pk,
            extra: if extra.is_empty() { None } else { Some(extra.join(", ")) },
            read_only: identity || computed || rowversion || generated != 0,
            comment: text(r, 15),
        });
    }

    // Foreign keys.
    let mut foreign_keys: Vec<ForeignKeyInfo> = Vec::new();
    for r in set(3) {
        let Some(fname) = text(r, 0) else { continue };
        if foreign_keys.last().is_none_or(|f| f.name != fname) {
            foreign_keys.push(ForeignKeyInfo {
                name: fname,
                ref_table: TableRef {
                    catalog: table.catalog.clone(),
                    schema: text(r, 2),
                    name: text(r, 3).unwrap_or_default(),
                },
                on_update: referential_action(text(r, 5)),
                on_delete: referential_action(text(r, 6)),
                ..Default::default()
            });
        }
        let fk = foreign_keys.last_mut().expect("fk");
        fk.columns.push(text(r, 1).unwrap_or_default());
        fk.ref_columns.push(text(r, 4).unwrap_or_default());
    }

    // Triggers: one row per event.
    let mut trig: BTreeMap<String, (bool, Vec<String>, Option<String>, bool)> = BTreeMap::new();
    for r in set(4) {
        let Some(tname) = text(r, 0) else { continue };
        let e = trig.entry(tname).or_insert_with(|| (flag(r, 1), Vec::new(), text(r, 3), flag(r, 4)));
        if let Some(ev) = text(r, 2) {
            e.1.push(ev);
        }
    }
    let triggers: Vec<TriggerInfo> = trig
        .into_iter()
        .map(|(name, (instead, events, definition, disabled))| {
            let mut timing = format!("{} {}", if instead { "INSTEAD OF" } else { "AFTER" }, events.join(", "));
            if disabled {
                timing.push_str(" (disabled)");
            }
            TriggerInfo { name, timing: Some(timing.trim().to_string()), definition }
        })
        .collect();

    let row_estimate = set(5).first().and_then(|r| int(r, 0)).map(|n| n.max(0) as u64);

    let ddl = if kind == ObjectKind::View {
        text(obj, 2)
    } else {
        let mut lines = ddl_cols;
        for idx in indexes.iter().filter(|i| i.constraint) {
            lines.push(format!(
                "    CONSTRAINT {} {} {} ({})",
                q(&idx.info.name),
                if idx.info.primary { "PRIMARY KEY" } else { "UNIQUE" },
                clustered(idx),
                key_list(idx)
            ));
        }
        for fk in &foreign_keys {
            let mut s = format!(
                "    CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                q(&fk.name),
                fk.columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", "),
                match &fk.ref_table.schema {
                    Some(s) => format!("{}.{}", q(s), q(&fk.ref_table.name)),
                    None => q(&fk.ref_table.name),
                },
                fk.ref_columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")
            );
            for (verb, action) in [("UPDATE", &fk.on_update), ("DELETE", &fk.on_delete)] {
                if let Some(a) = action.as_deref().filter(|a| *a != "NO ACTION") {
                    s.push_str(&format!(" ON {verb} {a}"));
                }
            }
            lines.push(s);
        }
        for r in set(6) {
            if let (Some(n), Some(def)) = (text(r, 0), text(r, 1)) {
                lines.push(format!("    CONSTRAINT {} CHECK {def}", q(&n)));
            }
        }
        let mut ddl = format!("CREATE TABLE {quoted_table} (\n{}\n);", lines.join(",\n"));
        for idx in indexes.iter().filter(|i| !i.constraint) {
            if let Some(def) = &idx.info.definition {
                ddl.push_str(&format!("\n{def};"));
            }
        }
        for t in &triggers {
            if let Some(def) = &t.definition {
                ddl.push_str(&format!("\nGO\n{}", def.trim()));
            }
        }
        Some(ddl)
    };

    Ok(TableDetails {
        table: tref,
        kind: Some(kind),
        columns,
        primary_key,
        // SQL Server has no stable row address (%%physloc%% moves with page splits).
        rowid: None,
        indexes: indexes.into_iter().map(|i| i.info).collect(),
        foreign_keys,
        triggers,
        ddl,
        row_estimate: if kind == ObjectKind::Table { row_estimate } else { None },
        comment: text(obj, 1),
        extra: Vec::new(),
    })
}

pub(crate) async fn definition(d: &MssqlDriver, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
    let schema = obj.schema.as_deref();
    match obj.kind {
        Some(ObjectKind::Table) => {
            let t = TableRef { catalog: None, schema: obj.schema.clone(), name: obj.name.clone() };
            Ok(table_details(d, &t).await?.ddl)
        }
        Some(ObjectKind::Index) => {
            let Some(table) = obj.table.clone() else { return Ok(None) };
            let t = TableRef { catalog: None, schema: obj.schema.clone(), name: table };
            let details = table_details(d, &t).await?;
            Ok(details.indexes.into_iter().find(|i| i.name == obj.name).and_then(|i| i.definition))
        }
        Some(ObjectKind::Sequence) => {
            let sql = format!(
                "SELECT s.name, sq.name, TYPE_NAME(sq.user_type_id), CAST(sq.start_value AS nvarchar(40)),
                        CAST(sq.increment AS nvarchar(40)), CAST(sq.minimum_value AS nvarchar(40)),
                        CAST(sq.maximum_value AS nvarchar(40)), sq.is_cycling, sq.is_cached, sq.cache_size
                   FROM sys.sequences sq JOIN sys.schemas s ON s.schema_id = sq.schema_id
                  WHERE sq.object_id = OBJECT_ID({})",
                object_name_literal(schema, &obj.name)
            );
            let sets = d.meta_sets(None, &sql).await?;
            let Some(r) = sets.first().and_then(|s| s.first()) else { return Ok(None) };
            let mut s = format!(
                "CREATE SEQUENCE {}.{} AS {}\n    START WITH {}\n    INCREMENT BY {}\n    MINVALUE {}\n    MAXVALUE {}\n    {}",
                q(&text(r, 0).unwrap_or_default()),
                q(&text(r, 1).unwrap_or_default()),
                text(r, 2).unwrap_or_else(|| "bigint".into()),
                text(r, 3).unwrap_or_default(),
                text(r, 4).unwrap_or_default(),
                text(r, 5).unwrap_or_default(),
                text(r, 6).unwrap_or_default(),
                if flag(r, 7) { "CYCLE" } else { "NO CYCLE" },
            );
            if flag(r, 8) {
                match int(r, 9) {
                    Some(n) => s.push_str(&format!("\n    CACHE {n}")),
                    None => s.push_str("\n    CACHE"),
                }
            } else {
                s.push_str("\n    NO CACHE");
            }
            s.push(';');
            Ok(Some(s))
        }
        _ => {
            let sql = format!("SELECT OBJECT_DEFINITION(OBJECT_ID({}))", object_name_literal(schema, &obj.name));
            let sets = d.meta_sets(None, &sql).await?;
            Ok(sets.first().and_then(|s| s.first()).and_then(|r| text(r, 0)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_schemas() {
        for s in ["sys", "INFORMATION_SCHEMA", "guest", "db_owner", "db_datareader"] {
            assert!(is_system_schema(s), "{s}");
        }
        assert!(!is_system_schema("dbo"));
        assert!(!is_system_schema("sales"));
    }

    #[test]
    fn literals() {
        assert_eq!(object_name_literal(Some("dbo"), "it's]"), "N'[dbo].[it''s]]]'");
        assert_eq!(object_name_literal(None, "t"), "N'[t]'");
        assert_eq!(referential_action(Some("SET_NULL".into())).as_deref(), Some("SET NULL"));
    }
}
