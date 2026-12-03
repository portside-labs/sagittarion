//! Runs a [`Cmd`] and writes what it produced into the [`ExecContext`].

use std::time::Instant;

use anyhow::anyhow;
use mongodb::Cursor;
use mongodb::bson::{Bson, Document, RawBsonRef, RawDocumentBuf, doc};
use sag_core::{ColumnMeta, DbError, ExecContext, ValueKind};

use crate::render::{DocWriter, Mode, Sampler, Shape, shell_repr, type_bit, write_value};
use crate::shell::{Cmd, CountHow, Limit, Show};
use crate::{MongoDriver, mongo_err};

/// Documents sampled to choose the columns.
const SAMPLE_DOCS: usize = 1000;
const SAMPLE_BYTES: usize = 8 << 20;

fn cancelled() -> anyhow::Error {
    anyhow!(DbError::new("Cancelled"))
}

/// Awaits `fut` unless the run is cancelled first.
pub async fn or_cancel<T>(ctx: &ExecContext, fut: impl IntoFuture<Output = T>) -> anyhow::Result<T> {
    tokio::select! {
        v = fut.into_future() => Ok(v),
        _ = ctx.cancel_token().cancelled() => Err(cancelled()),
    }
}

pub async fn run(drv: &MongoDriver, cmd: Cmd, ctx: &ExecContext, started: Instant) -> anyhow::Result<()> {
    match cmd {
        Cmd::Use(db) => {
            drv.set_current_db(&db);
            ctx.done(None, Some(format!("switched to db {db}")), started.elapsed());
            Ok(())
        }
        Cmd::Value(v) => {
            let mut w = ctx.rows(vec![ColumnMeta::new("value", "string", ValueKind::Text)]);
            w.col(0).push_str(&v);
            w.end_row();
            w.finish(false);
            Ok(())
        }
        Cmd::ShowDbs => show_dbs(drv, ctx).await,
        Cmd::ShowCollections { db } => show_collections(drv, &db, ctx).await,
        Cmd::Command { db, cmd, show, .. } => command(drv, &db, cmd, show, ctx, started).await,
        Cmd::Cursor { db, mut cmd, limit, .. } => {
            apply_limit(&mut cmd, limit, ctx.max_rows);
            let database = drv.client.database(&db);
            let cursor = or_cancel(ctx, database.run_cursor_command(cmd)).await?.map_err(mongo_err)?;
            stream(ctx, cursor).await
        }
        Cmd::Count { db, how } => {
            let n = count(drv, &db, how, ctx).await?;
            let mut w = ctx.rows(vec![ColumnMeta::new("count", "long", ValueKind::Int)]);
            w.col(0).push_i64(n);
            w.end_row();
            w.finish(false);
            Ok(())
        }
        Cmd::Insert { db, coll, docs, many, opts } => {
            let c = drv.client.database(&db).collection::<Document>(&coll);
            if many {
                let o: mongodb::options::InsertManyOptions = options(opts)?;
                let r = or_cancel(ctx, c.insert_many(docs).with_options(o)).await?.map_err(mongo_err)?;
                let mut ids: Vec<(usize, Bson)> = r.inserted_ids.into_iter().collect();
                ids.sort_by_key(|(i, _)| *i);
                let n = ids.len();
                let shown: Vec<String> = ids.iter().take(10).map(|(_, id)| shell_repr(id)).collect();
                let more = if n > 10 { format!(", … {} more", n - 10) } else { String::new() };
                let msg = format!("Inserted {n} document{}: {}{more}", if n == 1 { "" } else { "s" }, shown.join(", "));
                ctx.done(Some(n as u64), Some(msg), started.elapsed());
            } else {
                let o: mongodb::options::InsertOneOptions = options(opts)?;
                let doc = docs.into_iter().next().unwrap_or_default();
                let r = or_cancel(ctx, c.insert_one(doc).with_options(o)).await?.map_err(mongo_err)?;
                ctx.done(
                    Some(1),
                    Some(format!("Inserted 1 document: {}", shell_repr(&r.inserted_id))),
                    started.elapsed(),
                );
            }
            Ok(())
        }
        Cmd::Update { db, coll, filter, update, many, replace, opts } => {
            let c = drv.client.database(&db).collection::<Document>(&coll);
            let r = if replace {
                let Bson::Document(d) = update else { return Err(anyhow!("The replacement must be a document")) };
                let o: mongodb::options::ReplaceOptions = options(opts)?;
                or_cancel(ctx, c.replace_one(filter, d).with_options(o)).await?.map_err(mongo_err)?
            } else {
                let o: mongodb::options::UpdateOptions = options(opts)?;
                let modifications = match update {
                    Bson::Document(d) => mongodb::options::UpdateModifications::Document(d),
                    Bson::Array(stages) => mongodb::options::UpdateModifications::Pipeline(
                        stages.into_iter().filter_map(|s| s.as_document().cloned()).collect(),
                    ),
                    _ => return Err(anyhow!("The update must be a document or a pipeline")),
                };
                if many {
                    or_cancel(ctx, c.update_many(filter, modifications).with_options(o)).await?.map_err(mongo_err)?
                } else {
                    or_cancel(ctx, c.update_one(filter, modifications).with_options(o)).await?.map_err(mongo_err)?
                }
            };
            let mut msg = format!("Matched {}, modified {}", r.matched_count, r.modified_count);
            let mut affected = r.modified_count;
            if let Some(id) = &r.upserted_id {
                msg.push_str(&format!(", upserted {}", shell_repr(id)));
                affected += 1;
            }
            ctx.done(Some(affected), Some(msg), started.elapsed());
            Ok(())
        }
        Cmd::Delete { db, coll, filter, many, opts } => {
            let c = drv.client.database(&db).collection::<Document>(&coll);
            let o: mongodb::options::DeleteOptions = options(opts)?;
            let r = if many {
                or_cancel(ctx, c.delete_many(filter).with_options(o)).await?.map_err(mongo_err)?
            } else {
                or_cancel(ctx, c.delete_one(filter).with_options(o)).await?.map_err(mongo_err)?
            };
            let n = r.deleted_count;
            ctx.done(
                Some(n),
                Some(format!("Deleted {n} document{}", if n == 1 { "" } else { "s" })),
                started.elapsed(),
            );
            Ok(())
        }
    }
}

/// Typed driver options from the shell's options document.
fn options<T: serde::de::DeserializeOwned + Default>(opts: Document) -> anyhow::Result<T> {
    if opts.is_empty() {
        return Ok(T::default());
    }
    mongodb::bson::from_document(opts).map_err(|e| anyhow!(DbError::new(format!("Invalid options: {e}"))))
}

/// Pushes the row limit to the server: reading `max_rows + 1` documents tells whether more exist.
pub fn apply_limit(cmd: &mut Document, how: Limit, max_rows: Option<u64>) {
    let Some(m) = max_rows else { return };
    let want = m.saturating_add(1).min(i64::MAX as u64) as i64;
    match how {
        Limit::Find => {
            let user = match cmd.get("limit") {
                Some(Bson::Int32(v)) => *v as i64,
                Some(Bson::Int64(v)) => *v,
                Some(Bson::Double(v)) => *v as i64,
                _ => 0,
            };
            if user <= 0 || user > want {
                cmd.insert("limit", want);
            }
        }
        Limit::Pipeline => {
            if let Ok(p) = cmd.get_array_mut("pipeline") {
                p.push(Bson::Document(doc! {"$limit": want}));
            }
        }
        Limit::None => {}
    }
}

/// Streams a cursor's documents as rows.
pub async fn stream(ctx: &ExecContext, mut cursor: Cursor<Document>) -> anyhow::Result<()> {
    let cap = ctx.max_rows.map(|m| (m as usize).saturating_add(1)).unwrap_or(usize::MAX).min(SAMPLE_DOCS);
    let mut sample: Vec<RawDocumentBuf> = Vec::new();
    let mut sampler = Sampler::default();
    let mut bytes = 0usize;
    let mut exhausted = false;
    let token = ctx.cancel_token().clone();
    // Sample.
    let sampled = async {
        while sample.len() < cap && bytes < SAMPLE_BYTES {
            if !cursor.advance().await.map_err(mongo_err)? {
                exhausted = true;
                break;
            }
            let d = cursor.current().to_raw_document_buf();
            bytes += d.as_bytes().len();
            sampler.add(&d);
            sample.push(d);
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        r = sampled => r?,
        _ = token.cancelled() => return Err(cancelled()),
    }
    let complete = exhausted || (sample.len() < cap && !cursor.has_next());
    let shape = sampler.shape(complete);
    let mut w = ctx.rows(shape.columns.clone());
    let mut dw = DocWriter::new(shape);
    let mut stopped_at = None;
    for (i, d) in sample.iter().enumerate() {
        if !dw.write(&mut w, d) {
            stopped_at = Some(i);
            break;
        }
    }
    let mut limited = false;
    let more = match stopped_at {
        Some(i) if i + 1 < sample.len() => !ctx.is_cancelled(),
        Some(_) => {
            limited = !exhausted && !ctx.is_cancelled();
            false
        }
        None if exhausted => false,
        None => {
            let rest = async {
                while cursor.advance().await.map_err(mongo_err)? {
                    if !dw.write(&mut w, cursor.current()) {
                        return Ok::<bool, anyhow::Error>(true);
                    }
                }
                Ok(false)
            };
            let stopped = tokio::select! {
                r = rest => Some(r),
                _ = token.cancelled() => None,
            };
            match stopped {
                Some(Ok(true)) => limited = !ctx.is_cancelled(),
                Some(Ok(false)) | None => {}
                Some(Err(e)) => {
                    w.finish(false);
                    return Err(e);
                }
            }
            false
        }
    };
    // Stopped at the row limit: one more document says whether there were more.
    let more = more || (limited && or_cancel(ctx, cursor.advance()).await.ok().and_then(|r| r.ok()).unwrap_or(false));
    w.finish(more);
    Ok(())
}

/// Writes documents (an array in a command reply) as a table.
pub fn write_docs(ctx: &ExecContext, docs: &[Bson]) {
    let raws: Vec<RawDocumentBuf> =
        docs.iter().filter_map(|d| d.as_document()).filter_map(|d| RawDocumentBuf::from_document(d).ok()).collect();
    let mut sampler = Sampler::default();
    for r in &raws {
        sampler.add(r);
    }
    let shape = sampler.shape(true);
    let mut w = ctx.rows(shape.columns.clone());
    let mut dw = DocWriter::new(shape);
    let mut more = false;
    for (i, r) in raws.iter().enumerate() {
        if !dw.write(&mut w, r) {
            more = i + 1 < raws.len();
            break;
        }
    }
    w.finish(more);
}

/// Writes values as `value` rows.
pub fn write_values(ctx: &ExecContext, name: &str, values: &[Bson]) {
    let holder = doc! {"v": values.to_vec()};
    let Ok(raw) = RawDocumentBuf::from_document(&holder) else { return };
    let Ok(arr) = raw.get_array("v") else { return };
    let mut bits = 0u16;
    for v in arr.into_iter().flatten() {
        bits |= type_bit(&v);
    }
    let shape = Shape::single(name, bits);
    let mut w = ctx.rows(shape.columns.clone());
    let mut dw = DocWriter::new(shape);
    let mut more = false;
    let total = values.len();
    for (i, v) in arr.into_iter().flatten().enumerate() {
        if !dw.write_one(&mut w, v) {
            more = i + 1 < total;
            break;
        }
    }
    w.finish(more);
}

/// A command reply as `(field, value)` rows.
pub fn write_fields(ctx: &ExecContext, reply: &Document) {
    let mut w = ctx.rows(vec![
        ColumnMeta::new("field", "string", ValueKind::Text),
        ColumnMeta::new("value", "mixed", ValueKind::Text),
    ]);
    let Ok(raw) = RawDocumentBuf::from_document(reply) else { return };
    let mut scratch = String::new();
    for el in raw.iter() {
        let Ok((k, v)) = el else { break };
        if k == "$clusterTime" || k == "operationTime" {
            continue;
        }
        w.col(0).push_str(k);
        write_value(w.col(1), Mode::Text, v, &mut scratch);
        if !w.end_row() {
            break;
        }
    }
    w.finish(false);
}

async fn command(
    drv: &MongoDriver,
    db: &str,
    cmd: Document,
    show: Show,
    ctx: &ExecContext,
    started: Instant,
) -> anyhow::Result<()> {
    let database = drv.client.database(db);
    let reply = or_cancel(ctx, database.run_command(cmd)).await?;
    let reply = match (reply, &show) {
        (Err(e), Show::Drop(name)) if code_of(&e) == Some(26) => {
            ctx.done(None, Some(format!("Collection {name} does not exist")), started.elapsed());
            return Ok(());
        }
        (r, _) => r.map_err(mongo_err)?,
    };
    match show {
        Show::Fields => write_fields(ctx, &reply),
        Show::Message(m) => ctx.done(None, Some(m), started.elapsed()),
        Show::Drop(name) => ctx.done(None, Some(format!("Dropped collection {name}")), started.elapsed()),
        Show::Array(key) => {
            let docs = reply.get_array(key).cloned().unwrap_or_default();
            write_docs(ctx, &docs);
        }
        Show::Value(key) => {
            let v = reply.get(key).cloned().unwrap_or(Bson::Null);
            write_values(ctx, "value", &[v]);
        }
        Show::Values(key) => {
            let values = reply.get_array(key).cloned().unwrap_or_default();
            write_values(ctx, "value", &values);
        }
        Show::Modified => match reply.get("value") {
            Some(Bson::Document(d)) => write_docs(ctx, &[Bson::Document(d.clone())]),
            _ => {
                let upserted = reply.get_document("lastErrorObject").ok().and_then(|l| l.get("upserted")).cloned();
                match upserted {
                    Some(id) => ctx.done(Some(1), Some(format!("Upserted {}", shell_repr(&id))), started.elapsed()),
                    None => ctx.done(Some(0), Some("No document matched".into()), started.elapsed()),
                }
            }
        },
        Show::Indexes(names) => {
            let msg = if reply.get_str("note").is_ok_and(|n| n.contains("already exist")) {
                format!(
                    "Index{} already exist{}: {}",
                    plural(&names),
                    if names.len() == 1 { "s" } else { "" },
                    names.join(", ")
                )
            } else {
                format!("Created index{}: {}", plural(&names), names.join(", "))
            };
            ctx.done(None, Some(msg), started.elapsed());
        }
    }
    Ok(())
}

fn plural(v: &[String]) -> &'static str {
    if v.len() == 1 { "" } else { "es" }
}

pub fn code_of(e: &mongodb::error::Error) -> Option<i32> {
    match e.kind.as_ref() {
        mongodb::error::ErrorKind::Command(c) => Some(c.code),
        _ => None,
    }
}

pub async fn count(drv: &MongoDriver, db: &str, how: CountHow, ctx: &ExecContext) -> anyhow::Result<i64> {
    let database = drv.client.database(db);
    match how {
        CountHow::Command(cmd) => {
            let reply = or_cancel(ctx, database.run_command(cmd)).await?.map_err(mongo_err)?;
            Ok(number(reply.get("n")).unwrap_or(0))
        }
        CountHow::Pipeline(cmd) => {
            let mut cursor = or_cancel(ctx, database.run_cursor_command(cmd)).await?.map_err(mongo_err)?;
            if or_cancel(ctx, cursor.advance()).await?.map_err(mongo_err)? {
                let n = cursor.current().get("n").ok().flatten().and_then(|v| match v {
                    RawBsonRef::Int32(i) => Some(i as i64),
                    RawBsonRef::Int64(i) => Some(i),
                    RawBsonRef::Double(f) => Some(f as i64),
                    _ => None,
                });
                Ok(n.unwrap_or(0))
            } else {
                Ok(0)
            }
        }
    }
}

pub fn number(v: Option<&Bson>) -> Option<i64> {
    match v? {
        Bson::Int32(i) => Some(*i as i64),
        Bson::Int64(i) => Some(*i),
        Bson::Double(f) => Some(*f as i64),
        _ => None,
    }
}

async fn show_dbs(drv: &MongoDriver, ctx: &ExecContext) -> anyhow::Result<()> {
    let admin = drv.client.database("admin");
    let reply = or_cancel(ctx, admin.run_command(doc! {"listDatabases": 1})).await?.map_err(mongo_err)?;
    let mut dbs: Vec<Document> = reply
        .get_array("databases")
        .map(|a| a.iter().filter_map(|d| d.as_document().cloned()).collect())
        .unwrap_or_default();
    dbs.sort_by(|a, b| sag_core::natural_cmp(a.get_str("name").unwrap_or(""), b.get_str("name").unwrap_or("")));
    let mut w = ctx.rows(vec![
        ColumnMeta::new("name", "string", ValueKind::Text),
        ColumnMeta::new("sizeOnDisk", "long", ValueKind::Int),
        ColumnMeta::new("empty", "bool", ValueKind::Bool),
    ]);
    for d in &dbs {
        w.col(0).push_str(d.get_str("name").unwrap_or(""));
        match number(d.get("sizeOnDisk")) {
            Some(n) => w.col(1).push_i64(n),
            None => w.col(1).push_null(),
        }
        match d.get_bool("empty") {
            Ok(b) => w.col(2).push_bool(b),
            Err(_) => w.col(2).push_null(),
        }
        if !w.end_row() {
            break;
        }
    }
    w.finish(false);
    Ok(())
}

async fn show_collections(drv: &MongoDriver, db: &str, ctx: &ExecContext) -> anyhow::Result<()> {
    let mut list = crate::meta::list_collections(drv, db, true).await?;
    list.sort_by(|a, b| sag_core::natural_cmp(&a.0, &b.0));
    let mut w = ctx.rows(vec![
        ColumnMeta::new("name", "string", ValueKind::Text),
        ColumnMeta::new("type", "string", ValueKind::Text),
    ]);
    for (name, ty, _) in &list {
        w.col(0).push_str(name);
        w.col(1).push_str(ty);
        if !w.end_row() {
            break;
        }
    }
    w.finish(false);
    Ok(())
}
