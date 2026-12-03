//! Sidebar metadata: databases, collections and views, inferred fields, indexes.

use futures::{StreamExt, TryStreamExt};
use mongodb::bson::{Bson, Document, doc};
use sag_core::{
    Catalog, ColumnInfo, IndexInfo, ListRequest, ObjectKind, ObjectRef, ObjectSummary, SchemaSummary, TableDetails,
    TableRef, ValueKind, format, natural_cmp,
};

use crate::render::{Sampler, T_NULL, bson_json, kind_of, type_names};
use crate::{MongoDriver, mongo_err};

/// Fields are inferred from this many sampled documents.
pub const SAMPLE: i32 = 200;
/// Databases whose collections are counted for the catalog.
const MAX_COUNTED_DBS: usize = 50;
/// Collections whose document counts are fetched for the sidebar.
const MAX_COUNTED_COLLECTIONS: usize = 100;

pub fn is_system_db(name: &str) -> bool {
    matches!(name, "admin" | "local" | "config")
}

/// Internal collections not worth listing.
fn hidden(name: &str) -> bool {
    name == "system.views" || name.starts_with("system.buckets.")
}

/// `(name, type, listCollections entry)` of the collections and views in `db`.
pub async fn list_collections(
    drv: &MongoDriver,
    db: &str,
    name_only: bool,
) -> anyhow::Result<Vec<(String, String, Document)>> {
    list_collections_where(drv, db, name_only, None).await
}

async fn list_collections_where(
    drv: &MongoDriver,
    db: &str,
    name_only: bool,
    filter: Option<Document>,
) -> anyhow::Result<Vec<(String, String, Document)>> {
    let mut cmd = doc! {"listCollections": 1, "nameOnly": name_only};
    if name_only {
        cmd.insert("authorizedCollections", true);
    }
    if let Some(f) = filter {
        cmd.insert("filter", f);
    }
    let database = drv.client.database(db);
    let cursor = database.run_cursor_command(cmd).await.map_err(mongo_err)?;
    let docs: Vec<Document> = cursor.try_collect().await.map_err(mongo_err)?;
    Ok(docs
        .into_iter()
        .filter_map(|d| {
            let name = d.get_str("name").ok()?.to_string();
            let ty = d.get_str("type").unwrap_or("collection").to_string();
            (!hidden(&name)).then_some((name, ty, d))
        })
        .collect())
}

fn kind_of_type(ty: &str) -> ObjectKind {
    if ty == "view" { ObjectKind::View } else { ObjectKind::Collection }
}

pub async fn catalog(drv: &MongoDriver) -> anyhow::Result<Catalog> {
    let current = drv.current_db();
    let admin = drv.client.database("admin");
    let mut names: Vec<String> = match admin.run_command(doc! {"listDatabases": 1, "nameOnly": true}).await {
        Ok(reply) => reply
            .get_array("databases")
            .map(|a| a.iter().filter_map(|d| d.as_document()?.get_str("name").ok().map(str::to_string)).collect())
            .unwrap_or_default(),
        // Users without listDatabases still see their own database.
        Err(e) if crate::exec::code_of(&e) == Some(13) => Vec::new(),
        Err(e) => return Err(mongo_err(e)),
    };
    for d in [current.clone(), drv.default_db.clone()] {
        if !names.contains(&d) {
            names.push(d);
        }
    }
    names.sort_by(|a, b| {
        let key = |n: &String| (n != &current, is_system_db(n));
        key(a).cmp(&key(b)).then_with(|| natural_cmp(a, b))
    });
    let counted: Vec<Option<(u64, u64)>> = futures::stream::iter(names.clone().into_iter().enumerate())
        .map(|(i, name): (usize, String)| async move {
            if i >= MAX_COUNTED_DBS {
                return None;
            }
            let list = list_collections(drv, &name, true).await.ok()?;
            let views = list.iter().filter(|(_, t, _)| t == "view").count() as u64;
            Some((list.len() as u64 - views, views))
        })
        .buffered(8)
        .collect()
        .await;
    let schemas = names
        .iter()
        .zip(counted)
        .map(|(name, c)| SchemaSummary {
            name: name.clone(),
            counts: vec![(ObjectKind::Collection, c.map(|c| c.0)), (ObjectKind::View, c.map(|c| c.1))],
            system: is_system_db(name),
        })
        .collect();
    Ok(Catalog { schemas, default_schema: Some(current), flat: false })
}

/// Escapes regular expression metacharacters.
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\^$.|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub async fn list_objects(drv: &MongoDriver, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    let db = req.schema.clone().unwrap_or_else(|| drv.current_db());
    let mut filter = Document::new();
    match req.kind {
        None => {}
        Some(ObjectKind::Collection) => {
            filter.insert("type", doc! {"$in": ["collection", "timeseries"]});
        }
        Some(ObjectKind::View) => {
            filter.insert("type", "view");
        }
        Some(_) => return Ok(Vec::new()),
    }
    if let Some(f) = req.filter.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
        filter.insert("name", doc! {"$regex": regex_escape(f), "$options": "i"});
    }
    let mut list = list_collections_where(drv, &db, false, (!filter.is_empty()).then_some(filter)).await?;
    list.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    if let Some(limit) = req.limit {
        list.truncate(limit);
    }
    // Counts are cheap (collection metadata) for ordinary collections.
    let count_them = list.iter().filter(|(_, t, _)| t == "collection").count() <= MAX_COUNTED_COLLECTIONS;
    let database = drv.client.database(&db);
    let out: Vec<ObjectSummary> = futures::stream::iter(list)
        .map(|(name, ty, info)| {
            let database = database.clone();
            let db = db.clone();
            async move {
                let mut o = ObjectSummary::new(kind_of_type(&ty), Some(&db), name.clone());
                let options = info.get_document("options").cloned().unwrap_or_default();
                o.detail = match ty.as_str() {
                    "view" => options.get_str("viewOn").ok().map(|v| format!("view on {v}")),
                    "timeseries" => Some("time series".into()),
                    _ if options.get_bool("capped").unwrap_or(false) => Some("capped".into()),
                    _ => None,
                };
                if count_them
                    && ty == "collection"
                    && let Ok(r) = database.run_command(doc! {"count": &name}).await
                {
                    o.row_estimate = crate::exec::number(r.get("n")).map(|n| n.max(0) as u64);
                }
                o
            }
        })
        .buffered(16)
        .collect()
        .await;
    Ok(out)
}

async fn collection_info(drv: &MongoDriver, db: &str, name: &str) -> anyhow::Result<Option<(String, Document)>> {
    let list = list_collections_where(drv, db, false, Some(doc! {"name": name})).await?;
    Ok(list.into_iter().next().map(|(_, ty, info)| (ty, info.get_document("options").cloned().unwrap_or_default())))
}

/// Field names and types seen in a sample of the collection.
pub async fn sample_fields(drv: &MongoDriver, db: &str, coll: &str, view: bool, size: i32) -> anyhow::Result<Sampler> {
    let stage = if view {
        doc! {"$limit": size}
    } else {
        doc! {"$sample": {"size": size}}
    };
    let cmd = doc! {"aggregate": coll, "pipeline": [stage], "cursor": {}, "maxTimeMS": 15_000};
    let mut cursor = drv.client.database(db).run_cursor_command(cmd).await.map_err(mongo_err)?;
    let mut sampler = Sampler::default();
    while cursor.advance().await.map_err(mongo_err)? {
        sampler.add(cursor.current());
    }
    Ok(sampler)
}

pub async fn table_details(drv: &MongoDriver, table: &TableRef) -> anyhow::Result<TableDetails> {
    let db = table.schema.clone().unwrap_or_else(|| drv.current_db());
    let name = table.name.as_str();
    let (ty, options) = collection_info(drv, &db, name)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Collection {db}.{name} does not exist"))?;
    let view = ty == "view";
    let sampler = sample_fields(drv, &db, name, view, SAMPLE).await?;
    let docs = sampler.docs();
    let mut columns: Vec<ColumnInfo> = sampler
        .fields()
        .into_iter()
        .map(|(field, bits, present)| {
            let (kind, _) = kind_of(bits);
            let pct = if docs == 0 { 100 } else { (present as u64 * 100 / docs as u64) as u32 };
            ColumnInfo {
                pk: (field == "_id" && !view).then_some(1),
                nullable: present < docs || bits & T_NULL != 0,
                data_type: type_names(bits),
                kind,
                extra: (pct < 100).then(|| format!("in {pct}% of sampled documents")),
                name: field,
                ..Default::default()
            }
        })
        .collect();
    if columns.is_empty() {
        columns.push(ColumnInfo {
            name: "_id".into(),
            data_type: "objectId".into(),
            kind: ValueKind::Text,
            pk: (!view).then_some(1),
            ..Default::default()
        });
    }
    let database = drv.client.database(&db);
    let mut indexes = Vec::new();
    let mut row_estimate = None;
    let mut extra: Vec<(String, String)> = vec![(
        "Type".into(),
        match ty.as_str() {
            "timeseries" => "time series".into(),
            other => other.to_string(),
        },
    )];
    if !view {
        if let Ok(cursor) = database.run_cursor_command(doc! {"listIndexes": name}).await {
            let specs: Vec<Document> = cursor.try_collect().await.unwrap_or_default();
            indexes = specs.iter().map(index_info).collect();
        }
        if ty == "collection"
            && let Ok(r) = database.run_command(doc! {"count": name}).await
        {
            row_estimate = crate::exec::number(r.get("n")).map(|n| n.max(0) as u64);
        }
        let stats = doc! {"aggregate": name, "pipeline": [{"$collStats": {"storageStats": {}}}], "cursor": {}};
        if let Ok(cursor) = database.run_cursor_command(stats).await {
            let docs: Vec<Document> = cursor.try_collect().await.unwrap_or_default();
            if let Some(s) = docs.first().and_then(|d| d.get_document("storageStats").ok()) {
                let n = |k: &str| crate::exec::number(s.get(k)).map(|v| v.max(0) as u64);
                if let Some(v) = n("count") {
                    extra.push(("Documents".into(), format::group_digits(v)));
                }
                if let Some(v) = n("size") {
                    extra.push(("Data size".into(), format::bytes(v)));
                }
                if let Some(v) = n("avgObjSize") {
                    extra.push(("Average document".into(), format::bytes(v)));
                }
                if let Some(v) = n("storageSize") {
                    extra.push(("Storage size".into(), format::bytes(v)));
                }
                if let Some(v) = n("totalIndexSize") {
                    extra.push(("Index size".into(), format::bytes(v)));
                }
            }
        }
    }
    if options.get_bool("capped").unwrap_or(false) {
        let max = crate::exec::number(options.get("size")).map(|s| format::bytes(s.max(0) as u64)).unwrap_or_default();
        extra.push(("Capped".into(), max));
    }
    if let Ok(v) = options.get_document("validator") {
        extra.push(("Validator".into(), bson_json(&Bson::Document(v.clone()))));
    }
    if let Ok(ts) = options.get_document("timeseries") {
        extra.push(("Time series".into(), bson_json(&Bson::Document(ts.clone()))));
    }
    if view && let Ok(on) = options.get_str("viewOn") {
        extra.push(("View on".into(), on.to_string()));
    }
    extra.push(("Fields sampled from".into(), format!("{} documents", format::group_digits(docs as u64))));
    Ok(TableDetails {
        table: TableRef { catalog: None, schema: Some(db.clone()), name: name.to_string() },
        kind: Some(kind_of_type(&ty)),
        columns,
        primary_key: if view { Vec::new() } else { vec!["_id".into()] },
        indexes,
        ddl: Some(ddl(name, &ty, &options)),
        row_estimate,
        extra,
        ..Default::default()
    })
}

fn index_info(spec: &Document) -> IndexInfo {
    let name = spec.get_str("name").unwrap_or("").to_string();
    let keys = spec.get_document("key").cloned().unwrap_or_default();
    let mut method = None;
    let columns = keys
        .iter()
        .map(|(k, v)| match v {
            Bson::String(m) => {
                method = Some(m.clone());
                k.clone()
            }
            Bson::Int32(-1) | Bson::Int64(-1) => format!("{k} DESC"),
            Bson::Double(f) if *f < 0.0 => format!("{k} DESC"),
            _ => k.clone(),
        })
        .collect();
    let mut def = spec.clone();
    def.remove("v");
    def.remove("ns");
    IndexInfo {
        primary: name == "_id_",
        unique: name == "_id_" || spec.get_bool("unique").unwrap_or(false),
        columns,
        method,
        definition: Some(bson_json(&Bson::Document(def))),
        name,
    }
}

fn js_str(s: &str) -> String {
    let mut out = String::new();
    crate::render::json_str(&mut out, s);
    out
}

fn ddl(name: &str, ty: &str, options: &Document) -> String {
    if ty == "view" {
        let on = options.get_str("viewOn").unwrap_or("");
        let pipeline = options.get("pipeline").cloned().unwrap_or(Bson::Array(vec![]));
        return format!("db.createView({}, {}, {})", js_str(name), js_str(on), pretty(&pipeline));
    }
    let mut opts = options.clone();
    opts.remove("uuid");
    if opts.is_empty() {
        format!("db.createCollection({})", js_str(name))
    } else {
        format!("db.createCollection({}, {})", js_str(name), pretty(&Bson::Document(opts)))
    }
}

/// Indented relaxed Extended JSON.
pub fn pretty(v: &Bson) -> String {
    serde_json::to_string_pretty(&v.clone().into_relaxed_extjson()).unwrap_or_else(|_| bson_json(v))
}

pub async fn definition(drv: &MongoDriver, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
    let db = obj.schema.clone().unwrap_or_else(|| drv.current_db());
    match obj.kind {
        Some(ObjectKind::View) | Some(ObjectKind::Collection) | None => {
            let Some((ty, options)) = collection_info(drv, &db, &obj.name).await? else { return Ok(None) };
            if ty == "view" {
                Ok(Some(pretty(&options.get("pipeline").cloned().unwrap_or(Bson::Array(vec![])))))
            } else {
                Ok(Some(ddl(&obj.name, &ty, &options)))
            }
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes() {
        let i = index_info(&doc! {"v": 2, "key": {"a": 1, "b": -1}, "name": "a_1_b_-1", "unique": true});
        assert_eq!(i.columns, ["a", "b DESC"]);
        assert!(i.unique && !i.primary);
        assert_eq!(i.definition.as_deref(), Some(r#"{"key": {"a": 1, "b": -1}, "name": "a_1_b_-1", "unique": true}"#));
        let t = index_info(&doc! {"key": {"_fts": "text", "_ftsx": 1}, "name": "t"});
        assert_eq!(t.method.as_deref(), Some("text"));
    }

    #[test]
    fn ddl_text() {
        assert_eq!(ddl("c", "collection", &doc! {}), "db.createCollection(\"c\")");
        assert!(
            ddl("v", "view", &doc! {"viewOn": "c", "pipeline": [{"$match": {"a": 1}}]})
                .starts_with("db.createView(\"v\", \"c\", [")
        );
        assert_eq!(regex_escape("a.b*"), "a\\.b\\*");
    }
}
