//! Data tabs: browsing a collection page, counting, and saving staged edits.

use std::collections::HashMap;
use std::time::Instant;

use anyhow::{anyhow, bail};
use mongodb::ClientSession;
use mongodb::bson::spec::BinarySubtype;
use mongodb::bson::{Binary, Bson, DateTime, Decimal128, Document, doc, oid::ObjectId};
use sag_core::{BrowseInfo, BrowseRequest, Change, DbError, ExecContext, Outcome, SortDir, TableRef, Value};

use crate::parse::{int_bson, parse_document, parse_iso_date, parse_value};
use crate::render::{
    OTHER, T_ARR, T_BIN, T_BOOL, T_DATE, T_DEC, T_DOC, T_DOUBLE, T_INT32, T_INT64, T_OID, T_STRING, T_UUID, bson_json,
};
use crate::shell::{CountHow, Limit};
use crate::{MongoDriver, mongo_err};

fn js_str(s: &str) -> String {
    let mut out = String::new();
    crate::render::json_str(&mut out, s);
    out
}

pub async fn browse(drv: &MongoDriver, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
    let db = req.table.schema.clone().unwrap_or_else(|| drv.current_db());
    let coll = req.table.name.clone();
    let filter_text = req.filter.as_deref().unwrap_or("").trim();
    let filter = parse_document(filter_text).map_err(|e| anyhow!(e.into_db(filter_text)))?;
    let mut sort = Document::new();
    for (col, dir) in &req.order_by {
        if col == OTHER {
            continue;
        }
        sort.insert(col.clone(), if *dir == SortDir::Desc { -1 } else { 1 });
    }
    let mut shell = format!("db.getCollection({}).find({})", js_str(&coll), bson_json(&Bson::Document(filter.clone())));
    let mut cmd = doc! {"find": &coll, "filter": filter};
    if !sort.is_empty() {
        shell.push_str(&format!(".sort({})", bson_json(&Bson::Document(sort.clone()))));
        cmd.insert("sort", sort);
    }
    if req.offset > 0 {
        shell.push_str(&format!(".skip({})", req.offset));
        cmd.insert("skip", req.offset.min(i64::MAX as u64) as i64);
    }
    if let Some(l) = req.limit {
        shell.push_str(&format!(".limit({l})"));
    }
    let mut ctx = ctx.clone();
    ctx.statement = shell.clone();
    ctx.max_rows = req.limit;
    crate::exec::apply_limit(&mut cmd, Limit::Find, req.limit);
    let database = drv.client.database(&db);
    let cursor = crate::exec::or_cancel(&ctx, database.run_cursor_command(cmd)).await?.map_err(mongo_err)?;
    crate::exec::stream(&ctx, cursor).await?;
    let mut key = Vec::new();
    if let Some(Outcome::Rows(rs)) = ctx.run.outcomes().into_iter().rev().find(|o| matches!(o, Outcome::Rows(_)))
        && let Some(i) = rs.columns.iter().position(|c| c.name == "_id")
    {
        key.push(("_id".to_string(), i));
    }
    sag_core::complete_browse_key(req, &ctx, &mut key);
    Ok(BrowseInfo { sql: shell, key })
}

pub async fn count(drv: &MongoDriver, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
    let db = table.schema.clone().unwrap_or_else(|| drv.current_db());
    let text = filter.unwrap_or("").trim();
    let filter = parse_document(text).map_err(|e| anyhow!(e.into_db(text)))?;
    let how = if filter.is_empty() {
        CountHow::Command(doc! {"count": &table.name})
    } else {
        CountHow::Pipeline(doc! {
            "aggregate": &table.name,
            "pipeline": [{"$match": filter}, {"$group": {"_id": 1, "n": {"$sum": 1}}}],
            "cursor": {},
        })
    };
    let run = std::sync::Arc::new(sag_core::Run::default());
    let ctx = ExecContext::new(run, "count");
    let n = crate::exec::count(drv, &db, how, &ctx).await?;
    Ok(Some(n.max(0) as u64))
}

// ---------------------------------------------------------------------------------------------------------
// Saving edits
// ---------------------------------------------------------------------------------------------------------

/// Most common type per field, from a sample (for inserts and fields a document does not have yet).
type FieldTypes = HashMap<String, u16>;

/// Candidate `_id` values for a grid value: the grid shows ObjectIds, dates and UUIDs as text.
fn id_candidates(v: &Value) -> Vec<Bson> {
    match v {
        Value::Null | Value::Default => vec![Bson::Null],
        Value::Bool(b) => vec![Bson::Boolean(*b)],
        Value::Int(i) => vec![Bson::Int64(*i)],
        Value::UInt(u) => vec![if *u <= i64::MAX as u64 { Bson::Int64(*u as i64) } else { Bson::Double(*u as f64) }],
        Value::Float(f) => vec![Bson::Double(*f)],
        Value::Bytes(b) => vec![Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: b.clone() })],
        Value::Text(s) => {
            let t = s.trim();
            let mut out = Vec::new();
            if let Ok(o) = ObjectId::parse_str(t) {
                out.push(Bson::ObjectId(o));
            }
            out.push(Bson::String(s.clone()));
            if let Ok(u) = uuid::Uuid::parse_str(t) {
                out.push(crate::parse::uuid_bson(u));
            }
            if let Some(ms) = parse_iso_date(t) {
                out.push(Bson::DateTime(DateTime::from_millis(ms)));
            }
            if let Ok(i) = t.parse::<i64>() {
                out.push(Bson::Int64(i));
            } else if let Ok(f) = t.parse::<f64>() {
                out.push(Bson::Double(f));
            }
            if t.contains('.')
                && let Ok(d) = t.parse::<Decimal128>()
            {
                out.push(Bson::Decimal128(d));
            }
            if (t.starts_with(['{', '[']) || t.contains('('))
                && let Ok(b) = parse_value(t)
            {
                out.push(b);
            }
            out
        }
    }
}

/// A representative value of the most specific type in `bits`, to coerce like.
fn exemplar(bits: u16) -> Option<Bson> {
    // Order: prefer the specific types over string.
    let pick = [T_OID, T_DATE, T_DEC, T_DOUBLE, T_INT64, T_INT32, T_BOOL, T_DOC, T_ARR, T_UUID, T_BIN, T_STRING]
        .into_iter()
        .find(|b| bits & b != 0)?;
    Some(match pick {
        T_OID => Bson::ObjectId(ObjectId::from_bytes([0; 12])),
        T_DATE => Bson::DateTime(DateTime::from_millis(0)),
        T_DEC => Bson::Decimal128("0".parse().ok()?),
        T_DOUBLE => Bson::Double(0.0),
        T_INT64 => Bson::Int64(0),
        T_INT32 => Bson::Int32(0),
        T_BOOL => Bson::Boolean(false),
        T_DOC => Bson::Document(Document::new()),
        T_ARR => Bson::Array(Vec::new()),
        T_UUID => crate::parse::uuid_bson(uuid::Uuid::nil()),
        T_BIN => Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: Vec::new() }),
        _ => Bson::String(String::new()),
    })
}

/// Shell constructor syntax that overrides the field's current type (`ObjectId("…")`, `ISODate("…")`...).
fn explicit(text: &str) -> Option<Bson> {
    let t = text.trim();
    const CTORS: &[&str] = &[
        "ObjectId(",
        "ISODate(",
        "new Date(",
        "NumberLong(",
        "NumberInt(",
        "NumberDecimal(",
        "Decimal128(",
        "UUID(",
        "Timestamp(",
        "BinData(",
        "Long(",
        "Int32(",
        "Double(",
    ];
    if CTORS.iter().any(|c| t.starts_with(c)) && t.ends_with(')') { parse_value(t).ok() } else { None }
}

fn bad(field: &str, what: &str, text: &str) -> anyhow::Error {
    anyhow!(DbError::new(format!("{field}: {text:?} is not a valid {what}")))
}

/// Converts a grid value to BSON of the same type as `like` (the field's current value, or an exemplar of
/// its usual type).
pub fn coerce(field: &str, v: &Value, like: Option<&Bson>) -> anyhow::Result<Bson> {
    if let Value::Text(s) = v
        && let Some(b) = explicit(s)
    {
        return Ok(b);
    }
    Ok(match (v, like) {
        (Value::Null | Value::Default, _) => Bson::Null,
        (Value::Text(s), Some(Bson::ObjectId(_))) => {
            Bson::ObjectId(ObjectId::parse_str(s.trim()).map_err(|_| bad(field, "ObjectId (24 hex digits)", s))?)
        }
        (Value::Text(s), Some(Bson::DateTime(_))) => match parse_iso_date(s) {
            Some(ms) => Bson::DateTime(DateTime::from_millis(ms)),
            None => match parse_value(s) {
                Ok(b @ Bson::DateTime(_)) => b,
                _ => return Err(bad(field, "date (ISO-8601 such as 2024-01-31T12:00:00Z)", s)),
            },
        },
        (Value::Int(i), Some(Bson::DateTime(_))) => Bson::DateTime(DateTime::from_millis(*i)),
        (Value::Text(s), Some(Bson::Decimal128(_))) => {
            Bson::Decimal128(s.trim().parse::<Decimal128>().map_err(|_| bad(field, "decimal", s))?)
        }
        (Value::Int(i), Some(Bson::Decimal128(_))) => {
            Bson::Decimal128(i.to_string().parse().map_err(|_| bad(field, "decimal", &i.to_string()))?)
        }
        (Value::Float(f), Some(Bson::Decimal128(_))) => {
            let t = sag_core::format::float_to_string(*f);
            Bson::Decimal128(t.parse().map_err(|_| bad(field, "decimal", &t))?)
        }
        (Value::Text(s), Some(Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_))) => {
            let t = s.trim();
            if let Ok(i) = t.parse::<i64>() {
                like_int(i, like)
            } else if let Ok(f) = t.parse::<f64>() {
                Bson::Double(f)
            } else {
                return Err(bad(field, "number", s));
            }
        }
        (Value::Int(i), Some(Bson::Int64(_))) => Bson::Int64(*i),
        (Value::Int(i), Some(Bson::Double(_))) => Bson::Double(*i as f64),
        (Value::Int(i), _) => int_bson(*i),
        (Value::UInt(u), _) => match i64::try_from(*u) {
            Ok(i) => coerce(field, &Value::Int(i), like)?,
            Err(_) => Bson::Double(*u as f64),
        },
        (Value::Float(f), Some(Bson::Int32(_) | Bson::Int64(_))) if f.fract() == 0.0 && f.abs() < 9.0e15 => {
            like_int(*f as i64, like)
        }
        (Value::Float(f), _) => Bson::Double(*f),
        (Value::Bool(b), _) => Bson::Boolean(*b),
        (Value::Text(s), Some(Bson::Boolean(_))) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Bson::Boolean(true),
            "false" | "0" | "no" => Bson::Boolean(false),
            _ => return Err(bad(field, "boolean", s)),
        },
        (Value::Text(s), Some(Bson::Document(_) | Bson::Array(_))) => {
            parse_value(s).map_err(|e| anyhow!(DbError::new(format!("{field}: {}", e.into_db(s).message))))?
        }
        (Value::Text(s), Some(Bson::Binary(b))) => {
            if b.subtype == BinarySubtype::Uuid {
                crate::parse::uuid_bson(uuid::Uuid::parse_str(s.trim()).map_err(|_| bad(field, "UUID", s))?)
            } else {
                let bytes = sag_core::format::hex_to_bytes(s).ok_or_else(|| bad(field, "hex string (\\x…)", s))?;
                Bson::Binary(Binary { subtype: b.subtype, bytes })
            }
        }
        (Value::Bytes(bytes), Some(Bson::Binary(b))) => {
            Bson::Binary(Binary { subtype: b.subtype, bytes: bytes.clone() })
        }
        (Value::Bytes(bytes), _) => Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: bytes.clone() }),
        (Value::Text(s), Some(Bson::Timestamp(_) | Bson::RegularExpression(_) | Bson::JavaScriptCode(_))) => {
            parse_value(s).map_err(|e| anyhow!(DbError::new(format!("{field}: {}", e.into_db(s).message))))?
        }
        (Value::Text(s), None) => {
            let t = s.trim_start();
            if t.starts_with(['{', '[']) {
                parse_value(s).unwrap_or_else(|_| Bson::String(s.clone()))
            } else {
                Bson::String(s.clone())
            }
        }
        (Value::Text(s), _) => Bson::String(s.clone()),
    })
}

fn like_int(i: i64, like: Option<&Bson>) -> Bson {
    match like {
        Some(Bson::Int64(_)) => Bson::Int64(i),
        Some(Bson::Double(_)) => Bson::Double(i as f64),
        _ => int_bson(i),
    }
}

/// Parses the `$other` column (fields outside the sampled columns).
fn other_fields(v: &Value) -> anyhow::Result<Document> {
    match v {
        Value::Null | Value::Default => Ok(Document::new()),
        Value::Text(s) if s.trim().is_empty() => Ok(Document::new()),
        Value::Text(s) => match parse_value(s) {
            Ok(Bson::Document(d)) => Ok(d),
            Ok(_) => bail!("{OTHER} must be a document of fields"),
            Err(e) => Err(anyhow!(DbError::new(format!("{OTHER}: {}", e.into_db(s).message)))),
        },
        _ => bail!("{OTHER} must be a document of fields"),
    }
}

struct Target {
    db: String,
    coll: String,
}

fn target(drv: &MongoDriver, t: &TableRef) -> Target {
    Target { db: t.schema.clone().unwrap_or_else(|| drv.current_db()), coll: t.name.clone() }
}

/// Finds the one document a grid key stands for; returns it whole.
async fn resolve(
    drv: &MongoDriver,
    t: &Target,
    key: &[(String, Value)],
    session: Option<&mut ClientSession>,
) -> anyhow::Result<Document> {
    let Some((_, idv)) = key.iter().find(|(k, _)| k == "_id") else {
        bail!("Rows of {} can only be changed by _id", t.coll);
    };
    let candidates = id_candidates(idv);
    let filter = doc! {"_id": {"$in": candidates}};
    let coll = drv.client.database(&t.db).collection::<Document>(&t.coll);
    let docs: Vec<Document> = match session {
        Some(s) => {
            let mut cursor = coll.find(filter).limit(2).session(&mut *s).await.map_err(mongo_err)?;
            let mut out = Vec::new();
            while let Some(d) = cursor.next(&mut *s).await {
                out.push(d.map_err(mongo_err)?);
            }
            out
        }
        None => {
            use futures::TryStreamExt;
            coll.find(filter).limit(2).await.map_err(mongo_err)?.try_collect().await.map_err(mongo_err)?
        }
    };
    let shown = match idv {
        Value::Text(s) => s.clone(),
        other => other.to_plain(),
    };
    match docs.len() {
        0 => bail!("No document with _id {shown} in {} (it may have been deleted)", t.coll),
        1 => Ok(docs.into_iter().next().unwrap()),
        _ => bail!("More than one document matches _id {shown} in {}", t.coll),
    }
}

async fn field_types(drv: &MongoDriver, t: &Target, cache: &mut HashMap<String, FieldTypes>) -> FieldTypes {
    let k = format!("{}.{}", t.db, t.coll);
    if let Some(f) = cache.get(&k) {
        return f.clone();
    }
    let mut out = FieldTypes::new();
    if let Ok(s) = crate::meta::sample_fields(drv, &t.db, &t.coll, false, 50).await {
        for (name, bits, _) in s.fields() {
            out.insert(name, bits);
        }
    }
    cache.insert(k, out.clone());
    out
}

/// The writes one change turns into, prepared before anything is written.
enum Op {
    Update { t: Target, id: Bson, set: Document, unset: Document },
    Insert { t: Target, doc: Document },
    Delete { t: Target, id: Bson },
}

async fn prepare(
    drv: &MongoDriver,
    change: &Change,
    types: &mut HashMap<String, FieldTypes>,
    session: Option<&mut ClientSession>,
) -> anyhow::Result<Op> {
    match change {
        Change::Update { table, key, values } => {
            let t = target(drv, table);
            let current = resolve(drv, &t, key, session).await?;
            let id = current.get("_id").cloned().unwrap_or(Bson::Null);
            let mut set = Document::new();
            let mut unset = Document::new();
            let mut known: Option<FieldTypes> = None;
            for (field, v) in values {
                if field == OTHER {
                    for (k, b) in other_fields(v)? {
                        set.insert(k, b);
                    }
                    continue;
                }
                if field == "_id" {
                    let new = coerce(field, v, Some(&id))?;
                    if new != id {
                        bail!("_id cannot be changed; insert a copy and delete the original instead");
                    }
                    continue;
                }
                if matches!(v, Value::Default) {
                    unset.insert(field.clone(), "");
                    continue;
                }
                let like = match current.get(field) {
                    Some(Bson::Null) | None => {
                        if known.is_none() {
                            known = Some(field_types(drv, &t, types).await);
                        }
                        known.as_ref().and_then(|k| k.get(field)).and_then(|b| exemplar(*b))
                    }
                    Some(b) => Some(b.clone()),
                };
                set.insert(field.clone(), coerce(field, v, like.as_ref())?);
            }
            Ok(Op::Update { t, id, set, unset })
        }
        Change::Insert { table, values } => {
            let t = target(drv, table);
            let known = field_types(drv, &t, types).await;
            let mut doc = Document::new();
            for (field, v) in values {
                if field == OTHER {
                    for (k, b) in other_fields(v)? {
                        doc.insert(k, b);
                    }
                    continue;
                }
                let empty =
                    matches!(v, Value::Default) || matches!(v, Value::Text(s) if s.is_empty() && field == "_id");
                if empty || (field == "_id" && matches!(v, Value::Null)) {
                    continue;
                }
                let like = known.get(field).and_then(|b| exemplar(*b));
                doc.insert(field.clone(), coerce(field, v, like.as_ref())?);
            }
            Ok(Op::Insert { t, doc })
        }
        Change::Delete { table, key } => {
            let t = target(drv, table);
            let current = resolve(drv, &t, key, session).await?;
            Ok(Op::Delete { t, id: current.get("_id").cloned().unwrap_or(Bson::Null) })
        }
    }
}

async fn write(drv: &MongoDriver, op: &Op, session: Option<&mut ClientSession>) -> anyhow::Result<()> {
    match op {
        Op::Update { t, id, set, unset } => {
            let mut update = Document::new();
            if !set.is_empty() {
                update.insert("$set", set.clone());
            }
            if !unset.is_empty() {
                update.insert("$unset", unset.clone());
            }
            if update.is_empty() {
                return Ok(());
            }
            let coll = drv.client.database(&t.db).collection::<Document>(&t.coll);
            let action = coll.update_one(doc! {"_id": id.clone()}, update);
            let r = match session {
                Some(s) => action.session(s).await,
                None => action.await,
            }
            .map_err(mongo_err)?;
            if r.matched_count != 1 {
                bail!("The document with _id {} in {} no longer exists", crate::render::shell_repr(id), t.coll);
            }
        }
        Op::Insert { t, doc } => {
            let coll = drv.client.database(&t.db).collection::<Document>(&t.coll);
            let action = coll.insert_one(doc.clone());
            match session {
                Some(s) => action.session(s).await,
                None => action.await,
            }
            .map_err(mongo_err)?;
        }
        Op::Delete { t, id } => {
            let coll = drv.client.database(&t.db).collection::<Document>(&t.coll);
            let action = coll.delete_one(doc! {"_id": id.clone()});
            let r = match session {
                Some(s) => action.session(s).await,
                None => action.await,
            }
            .map_err(mongo_err)?;
            if r.deleted_count != 1 {
                bail!("The document with _id {} in {} no longer exists", crate::render::shell_repr(id), t.coll);
            }
        }
    }
    Ok(())
}

pub async fn apply(drv: &MongoDriver, changes: &[Change]) -> anyhow::Result<u64> {
    if drv.read_only {
        bail!(DbError::new("This connection is read-only"));
    }
    if changes.is_empty() {
        return Ok(0);
    }
    let started = Instant::now();
    let mut types = HashMap::new();
    if drv.transactions {
        let mut s = drv.client.start_session().await.map_err(mongo_err)?;
        s.start_transaction().await.map_err(mongo_err)?;
        let result: anyhow::Result<()> = async {
            for (i, c) in changes.iter().enumerate() {
                let op = prepare(drv, c, &mut types, Some(&mut s))
                    .await
                    .map_err(|e| e.context(format!("Change {}", i + 1)))?;
                write(drv, &op, Some(&mut s)).await.map_err(|e| e.context(format!("Change {}", i + 1)))?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => s.commit_transaction().await.map_err(mongo_err)?,
            Err(e) => {
                let _ = s.abort_transaction().await;
                return Err(e.context("Nothing was saved"));
            }
        }
    } else {
        // No transactions (standalone server): check every change first, then write.
        let mut ops = Vec::with_capacity(changes.len());
        for (i, c) in changes.iter().enumerate() {
            ops.push(
                prepare(drv, c, &mut types, None)
                    .await
                    .map_err(|e| e.context(format!("Change {}; nothing was saved", i + 1)))?,
            );
        }
        for (i, op) in ops.iter().enumerate() {
            if let Err(e) = write(drv, op, None).await {
                return Err(e.context(format!(
                    "Change {} failed after {i} of {} were saved (this server does not support transactions)",
                    i + 1,
                    ops.len()
                )));
            }
        }
    }
    tracing::debug!("applied {} changes in {:?}", changes.len(), started.elapsed());
    Ok(changes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coercion_keeps_types() {
        let oid = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        assert_eq!(coerce("f", &Value::Text(oid.to_hex()), Some(&Bson::ObjectId(oid))).unwrap(), Bson::ObjectId(oid));
        assert_eq!(coerce("f", &Value::Int(5), Some(&Bson::Int64(1))).unwrap(), Bson::Int64(5));
        assert_eq!(coerce("f", &Value::Int(5), Some(&Bson::Double(1.0))).unwrap(), Bson::Double(5.0));
        assert_eq!(coerce("f", &Value::Float(5.0), Some(&Bson::Int32(1))).unwrap(), Bson::Int32(5));
        assert_eq!(coerce("f", &Value::Text("7".into()), Some(&Bson::Int32(1))).unwrap(), Bson::Int32(7));
        assert_eq!(
            coerce("f", &Value::Text("2024-01-31T12:00:00Z".into()), Some(&Bson::DateTime(DateTime::from_millis(0))))
                .unwrap(),
            Bson::DateTime(DateTime::from_millis(1_706_702_400_000))
        );
        assert_eq!(
            coerce("f", &Value::Text("{a: 1}".into()), Some(&Bson::Document(Document::new()))).unwrap(),
            Bson::Document(doc! {"a": 1})
        );
        assert_eq!(
            coerce("f", &Value::Text("{a: 1}".into()), Some(&Bson::String(String::new()))).unwrap(),
            Bson::String("{a: 1}".into())
        );
        assert_eq!(
            coerce(
                "f",
                &Value::Text("ObjectId('65a1b2c3d4e5f60718293a4b')".into()),
                Some(&Bson::String(String::new()))
            )
            .unwrap(),
            Bson::ObjectId(oid)
        );
        assert!(coerce("f", &Value::Text("x".into()), Some(&Bson::ObjectId(oid))).is_err());
        assert_eq!(
            coerce("f", &Value::Text("1.50".into()), Some(&Bson::Decimal128("0".parse().unwrap())))
                .unwrap()
                .to_string(),
            "1.50"
        );
        assert_eq!(
            coerce("f", &Value::Text("[1, 2]".into()), None).unwrap(),
            Bson::Array(vec![Bson::Int32(1), Bson::Int32(2)])
        );
        assert_eq!(coerce("f", &Value::Null, Some(&Bson::Int32(1))).unwrap(), Bson::Null);
    }

    #[test]
    fn id_candidates_cover_shown_forms() {
        let c = id_candidates(&Value::Text("65a1b2c3d4e5f60718293a4b".into()));
        assert!(matches!(c[0], Bson::ObjectId(_)));
        assert!(matches!(c[1], Bson::String(_)));
        let c = id_candidates(&Value::Text("3b241101-e2bb-4255-8caf-4136c566a962".into()));
        assert!(c.iter().any(|b| matches!(b, Bson::Binary(_))));
        assert_eq!(id_candidates(&Value::Int(4)), vec![Bson::Int64(4)]);
    }
}
