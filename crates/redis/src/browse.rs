//! Browsing one key: its contents streamed into the grid in chunks.
//!
//! | type    | rows                 | read with                              |
//! |---------|----------------------|----------------------------------------|
//! | string  | `value`              | GET                                    |
//! | hash    | `field, value`       | HSCAN (MATCH = the filter)             |
//! | list    | `index, value`       | LRANGE, a few chunks in flight         |
//! | set     | `member`             | SSCAN (MATCH = the filter)             |
//! | zset    | `member, score`      | ZRANGE … WITHSCORES (ZSCAN with filter)|
//! | stream  | `id, fields` (JSON)  | XRANGE … COUNT                         |
//! | ReJSON  | `value` (JSON)       | JSON.GET                               |
//! | TSDB    | `timestamp, value`   | TS.RANGE                               |

use futures::StreamExt;
use futures::stream::FuturesOrdered;
use redis::Value as RV;
use sag_core::{BrowseInfo, BrowseRequest, ColumnMeta, DbError, ExecContext, TableRef, ValueKind};

use crate::args::quote_arg;
use crate::reply::{self, parse_score, push, scalar_text};
use crate::{RedisDriver, db_of};

/// Elements per LRANGE / ZRANGE / XRANGE request.
const CHUNK: i64 = 10_000;
/// SCAN COUNT hint.
const SCAN_COUNT: usize = 5_000;
/// Range requests in flight while rows are written.
const IN_FLIGHT: usize = 4;

pub async fn key_type(drv: &RedisDriver, db: i64, key: &str) -> anyhow::Result<String> {
    let v = drv.meta_query(db, redis::cmd("TYPE").arg(key)).await?;
    Ok(scalar_text(&v).map(|s| s.into_owned()).unwrap_or_else(|| "none".into()))
}

/// A MATCH pattern from a filter: globs as given, plain text as a substring.
pub fn match_pattern(filter: Option<&str>) -> Option<String> {
    let f = filter.map(str::trim).filter(|f| !f.is_empty())?;
    if f.contains(['*', '?', '[']) { Some(f.to_string()) } else { Some(format!("*{f}*")) }
}

pub async fn browse(drv: &RedisDriver, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
    let db = db_of(drv, req.table.schema.as_deref())?;
    let key = req.table.name.as_str();
    let ty = key_type(drv, db, key).await?;
    let mut ctx = ctx.clone();
    ctx.max_rows = req.limit;
    let pattern = match_pattern(req.filter.as_deref());
    let qkey = quote_arg(key.as_bytes());
    let conn = drv.meta(db).await?;
    let b = Browser { drv, db, key, conn, offset: req.offset, limit: req.limit };
    let sql = match ty.as_str() {
        "none" => return Err(DbError::new(format!("The key {qkey} does not exist in db{db}")).into()),
        "string" => {
            b.string(&ctx).await?;
            format!("GET {qkey}")
        }
        "hash" => {
            b.scan("HSCAN", pattern.as_deref(), &ctx).await?;
            scan_sql("HSCAN", &qkey, pattern.as_deref())
        }
        "set" => {
            b.scan("SSCAN", pattern.as_deref(), &ctx).await?;
            scan_sql("SSCAN", &qkey, pattern.as_deref())
        }
        "zset" if pattern.is_some() => {
            b.scan("ZSCAN", pattern.as_deref(), &ctx).await?;
            scan_sql("ZSCAN", &qkey, pattern.as_deref())
        }
        "zset" => {
            b.ranges(Shape::Scores, &ctx).await?;
            format!(
                "ZRANGE {qkey} {} {} WITHSCORES",
                b.offset,
                b.limit.map(|l| (b.offset + l) as i64 - 1).unwrap_or(-1)
            )
        }
        "list" => {
            b.ranges(Shape::List, &ctx).await?;
            format!("LRANGE {qkey} {} {}", b.offset, b.limit.map(|l| (b.offset + l) as i64 - 1).unwrap_or(-1))
        }
        "stream" => {
            b.stream(&ctx).await?;
            format!("XRANGE {qkey} - + COUNT {CHUNK}")
        }
        "ReJSON-RL" => {
            b.json(&ctx).await?;
            format!("JSON.GET {qkey}")
        }
        "TSDB-TYPE" => {
            b.timeseries(&ctx).await?;
            format!("TS.RANGE {qkey} - +")
        }
        other => {
            return Err(DbError::new(format!(
                "Keys of type {other} cannot be browsed; inspect {qkey} with commands in the query editor"
            ))
            .into());
        }
    };
    Ok(BrowseInfo { sql, key: Vec::new() })
}

fn scan_sql(cmd: &str, qkey: &str, pattern: Option<&str>) -> String {
    match pattern {
        Some(p) => format!("{cmd} {qkey} 0 MATCH {} COUNT {SCAN_COUNT}", quote_arg(p.as_bytes())),
        None => format!("{cmd} {qkey} 0 COUNT {SCAN_COUNT}"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    List,
    Scores,
}

struct Browser<'a> {
    drv: &'a RedisDriver,
    db: i64,
    key: &'a str,
    conn: redis::aio::MultiplexedConnection,
    offset: u64,
    limit: Option<u64>,
}

impl Browser<'_> {
    async fn query(&self, cmd: &redis::Cmd) -> anyhow::Result<RV> {
        let mut c = self.conn.clone();
        cmd.query_async::<RV>(&mut c).await.map_err(crate::redis_err)
    }

    async fn string(&self, ctx: &ExecContext) -> anyhow::Result<()> {
        let v = self.query(redis::cmd("GET").arg(self.key)).await?;
        let kind = match &v {
            RV::BulkString(b) if std::str::from_utf8(b).is_err() => ValueKind::Binary,
            _ => ValueKind::Text,
        };
        let mut w = ctx.rows(vec![ColumnMeta::new("value", "string", kind)]);
        if self.offset == 0 && self.limit != Some(0) {
            let mut s = String::new();
            push(w.col(0), &v, &mut s);
            w.end_row();
        }
        w.finish(false);
        Ok(())
    }

    async fn json(&self, ctx: &ExecContext) -> anyhow::Result<()> {
        let v = self.query(redis::cmd("JSON.GET").arg(self.key)).await?;
        let mut w = ctx.rows(vec![ColumnMeta::new("value", "json", ValueKind::Json)]);
        if self.offset == 0 && self.limit != Some(0) {
            let mut s = String::new();
            push(w.col(0), &v, &mut s);
            w.end_row();
        }
        w.finish(false);
        Ok(())
    }

    /// HSCAN / SSCAN / ZSCAN to the end, skipping `offset` items.
    async fn scan(&self, cmd: &str, pattern: Option<&str>, ctx: &ExecContext) -> anyhow::Result<()> {
        let cols = match cmd {
            "HSCAN" => vec![
                ColumnMeta::new("field", "string", ValueKind::Text),
                ColumnMeta::new("value", "string", ValueKind::Text),
            ],
            "ZSCAN" => vec![
                ColumnMeta::new("member", "string", ValueKind::Text),
                ColumnMeta::new("score", "double", ValueKind::Float),
            ],
            _ => vec![ColumnMeta::new("member", "string", ValueKind::Text)],
        };
        let per_item = if cmd == "SSCAN" { 1 } else { 2 };
        let mut w = ctx.rows(cols);
        let mut skip = self.offset;
        let mut cursor = String::from("0");
        let mut scratch = String::new();
        let mut stopped = false;
        loop {
            let mut c = redis::cmd(cmd);
            c.arg(self.key).arg(&cursor);
            if let Some(p) = pattern {
                c.arg("MATCH").arg(p);
            }
            c.arg("COUNT").arg(SCAN_COUNT);
            let reply = tokio::select! {
                r = self.query(&c) => r?,
                _ = ctx.cancel_token().cancelled() => { stopped = true; break }
            };
            let (next, items) = split_scan(reply)?;
            for item in items.chunks(per_item) {
                if item.len() < per_item {
                    continue;
                }
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                push(w.col(0), &item[0], &mut scratch);
                if per_item == 2 {
                    if cmd == "ZSCAN" {
                        push_score(w.col(1), &item[1]);
                    } else {
                        push(w.col(1), &item[1], &mut scratch);
                    }
                }
                if !w.end_row() {
                    stopped = true;
                    break;
                }
            }
            cursor = next;
            if stopped || cursor == "0" {
                break;
            }
        }
        w.finish(stopped && cursor != "0" && !ctx.is_cancelled());
        Ok(())
    }

    /// LRANGE / ZRANGE in chunks, with a few requests in flight.
    async fn ranges(&self, shape: Shape, ctx: &ExecContext) -> anyhow::Result<()> {
        let len_cmd = if shape == Shape::List { "LLEN" } else { "ZCARD" };
        let len = match self.query(redis::cmd(len_cmd).arg(self.key)).await? {
            RV::Int(n) => n.max(0) as u64,
            other => scalar_text(&other).and_then(|s| s.parse().ok()).unwrap_or(0),
        };
        let start = self.offset.min(len);
        let end = match self.limit {
            Some(l) => (start + l).min(len),
            None => len,
        };
        let cols = if shape == Shape::List {
            vec![
                ColumnMeta::new("index", "integer", ValueKind::Int),
                ColumnMeta::new("value", "string", ValueKind::Text),
            ]
        } else {
            vec![
                ColumnMeta::new("member", "string", ValueKind::Text),
                ColumnMeta::new("score", "double", ValueKind::Float),
            ]
        };
        let mut w = ctx.rows(cols);
        let mut next = start;
        let mut pending = FuturesOrdered::new();
        let mut scratch = String::new();
        let mut stopped = false;
        let request = |from: u64| {
            let to = (from + CHUNK as u64).min(end) - 1;
            let mut c = redis::cmd(if shape == Shape::List { "LRANGE" } else { "ZRANGE" });
            c.arg(self.key).arg(from).arg(to);
            if shape == Shape::Scores {
                c.arg("WITHSCORES");
            }
            let mut conn = self.conn.clone();
            async move { (from, c.query_async::<RV>(&mut conn).await) }
        };
        while next < end && pending.len() < IN_FLIGHT {
            pending.push_back(request(next));
            next = (next + CHUNK as u64).min(end);
        }
        'outer: while let Some((from, res)) = tokio::select! {
            r = pending.next() => r,
            _ = ctx.cancel_token().cancelled() => None,
        } {
            let items = match res.map_err(crate::redis_err)? {
                RV::Array(a) | RV::Set(a) => a,
                _ => Vec::new(),
            };
            if next < end {
                pending.push_back(request(next));
                next = (next + CHUNK as u64).min(end);
            }
            match shape {
                Shape::List => {
                    for (i, v) in items.iter().enumerate() {
                        w.col(0).push_i64((from + i as u64) as i64);
                        push(w.col(1), v, &mut scratch);
                        if !w.end_row() {
                            stopped = true;
                            break 'outer;
                        }
                    }
                }
                Shape::Scores => {
                    let nested = items.iter().all(|i| matches!(i, RV::Array(a) if a.len() == 2));
                    if nested {
                        for i in &items {
                            if let RV::Array(a) = i {
                                push(w.col(0), &a[0], &mut scratch);
                                push_score(w.col(1), &a[1]);
                                if !w.end_row() {
                                    stopped = true;
                                    break 'outer;
                                }
                            }
                        }
                    } else {
                        for pair in items.chunks(2) {
                            if pair.len() < 2 {
                                continue;
                            }
                            push(w.col(0), &pair[0], &mut scratch);
                            push_score(w.col(1), &pair[1]);
                            if !w.end_row() {
                                stopped = true;
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        let more = stopped && w.rows() < end - start;
        w.finish(more && !ctx.is_cancelled());
        Ok(())
    }

    /// XRANGE in chunks; the next chunk starts after the last id read.
    async fn stream(&self, ctx: &ExecContext) -> anyhow::Result<()> {
        let mut w = ctx.rows(vec![
            ColumnMeta::new("id", "stream id", ValueKind::Text),
            ColumnMeta::new("fields", "hash", ValueKind::Json),
        ]);
        let mut skip = self.offset;
        let mut start = String::from("-");
        let mut scratch = String::new();
        let mut stopped = false;
        let mut exhausted = false;
        while !stopped {
            let c = redis::cmd("XRANGE").arg(self.key).arg(&start).arg("+").arg("COUNT").arg(CHUNK).to_owned();
            let reply = tokio::select! {
                r = self.query(&c) => r?,
                _ = ctx.cancel_token().cancelled() => break,
            };
            let entries = match reply {
                RV::Array(a) => a,
                _ => Vec::new(),
            };
            let n = entries.len();
            let mut last: Option<String> = None;
            for e in &entries {
                let RV::Array(a) = e else { continue };
                if a.len() != 2 {
                    continue;
                }
                last = scalar_text(&a[0]).map(|s| s.into_owned());
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                push(w.col(0), &a[0], &mut scratch);
                scratch.clear();
                fields_json(&a[1], &mut scratch);
                w.col(1).push_str(&scratch);
                if !w.end_row() {
                    stopped = true;
                    break;
                }
            }
            match last.and_then(|l| next_stream_id(&l)) {
                Some(next) if n as i64 == CHUNK => start = next,
                _ => {
                    exhausted = true;
                    break;
                }
            }
        }
        w.finish(stopped && !exhausted && !ctx.is_cancelled());
        Ok(())
    }

    /// RedisTimeSeries: TS.RANGE.
    async fn timeseries(&self, ctx: &ExecContext) -> anyhow::Result<()> {
        let mut c = redis::cmd("TS.RANGE");
        c.arg(self.key).arg("-").arg("+");
        if let Some(l) = self.limit {
            c.arg("COUNT").arg(self.offset + l);
        }
        let reply = self.query(&c).await?;
        let mut w = ctx.rows(vec![
            ColumnMeta::new("timestamp", "integer", ValueKind::Int),
            ColumnMeta::new("value", "double", ValueKind::Float),
        ]);
        if let RV::Array(samples) = reply {
            for s in samples.iter().skip(self.offset as usize) {
                let RV::Array(a) = s else { continue };
                if a.len() != 2 {
                    continue;
                }
                match &a[0] {
                    RV::Int(t) => w.col(0).push_i64(*t),
                    other => match scalar_text(other).and_then(|s| s.parse::<i64>().ok()) {
                        Some(t) => w.col(0).push_i64(t),
                        None => w.col(0).push_null(),
                    },
                }
                push_score(w.col(1), &a[1]);
                if !w.end_row() {
                    break;
                }
            }
        }
        w.finish(false);
        let _ = (self.drv, self.db);
        Ok(())
    }
}

fn split_scan(reply: RV) -> anyhow::Result<(String, Vec<RV>)> {
    match reply {
        RV::Array(mut a) if a.len() == 2 => {
            let items = match a.pop().unwrap() {
                RV::Array(v) | RV::Set(v) => v,
                RV::Map(m) => m.into_iter().flat_map(|(k, v)| [k, v]).collect(),
                _ => Vec::new(),
            };
            let cursor = scalar_text(&a[0]).map(|s| s.into_owned()).unwrap_or_else(|| "0".into());
            Ok((cursor, items))
        }
        other => Err(DbError::new(format!("Unexpected SCAN reply: {other:?}")).into()),
    }
}

fn push_score(col: &mut sag_core::ColumnBuilder, v: &RV) {
    match v {
        RV::Double(d) => col.push_f64(*d),
        RV::Int(i) => col.push_f64(*i as f64),
        other => match scalar_text(other).as_deref().and_then(parse_score) {
            Some(f) => col.push_f64(f),
            None => col.push_null(),
        },
    }
}

fn fields_json(v: &RV, out: &mut String) {
    match v {
        RV::Array(items) if items.len() % 2 == 0 => {
            out.push('{');
            for (i, pair) in items.chunks(2).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                reply::json_str(&scalar_text(&pair[0]).unwrap_or_default(), out);
                out.push(':');
                reply::json(&pair[1], out);
            }
            out.push('}');
        }
        RV::Nil => out.push_str("null"),
        other => reply::json(other, out),
    }
}

/// The smallest stream id after `id` (`ms-seq`), so the next XRANGE excludes it (works before Redis 6.2).
pub fn next_stream_id(id: &str) -> Option<String> {
    let (ms, seq) = id.split_once('-')?;
    let ms: u64 = ms.parse().ok()?;
    let seq: u64 = seq.parse().ok()?;
    Some(if seq == u64::MAX { format!("{}-0", ms.checked_add(1)?) } else { format!("{ms}-{}", seq + 1) })
}

/// Length of a key's collection: HLEN, LLEN, SCARD, ZCARD, XLEN; 1 for strings and JSON documents.
pub async fn count(drv: &RedisDriver, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
    let db = db_of(drv, table.schema.as_deref())?;
    let key = table.name.as_str();
    let ty = key_type(drv, db, key).await?;
    if match_pattern(filter).is_some() && matches!(ty.as_str(), "hash" | "set" | "zset") {
        // Counting matches would mean scanning the whole collection.
        return Ok(None);
    }
    let cmd = match ty.as_str() {
        "none" => return Ok(Some(0)),
        "string" | "ReJSON-RL" => return Ok(Some(1)),
        "hash" => "HLEN",
        "list" => "LLEN",
        "set" => "SCARD",
        "zset" => "ZCARD",
        "stream" => "XLEN",
        _ => return Ok(None),
    };
    let v = drv.meta_query(db, redis::cmd(cmd).arg(key)).await?;
    Ok(match v {
        RV::Int(n) => Some(n.max(0) as u64),
        other => scalar_text(&other).and_then(|s| s.parse().ok()),
    })
}

/// Columns a browse of a key of type `ty` produces.
pub fn browse_columns(ty: &str) -> Vec<ColumnMeta> {
    match ty {
        "hash" => vec![
            ColumnMeta::new("field", "string", ValueKind::Text),
            ColumnMeta::new("value", "string", ValueKind::Text),
        ],
        "list" => vec![
            ColumnMeta::new("index", "integer", ValueKind::Int),
            ColumnMeta::new("value", "string", ValueKind::Text),
        ],
        "set" => vec![ColumnMeta::new("member", "string", ValueKind::Text)],
        "zset" => vec![
            ColumnMeta::new("member", "string", ValueKind::Text),
            ColumnMeta::new("score", "double", ValueKind::Float),
        ],
        "stream" => vec![
            ColumnMeta::new("id", "stream id", ValueKind::Text),
            ColumnMeta::new("fields", "hash", ValueKind::Json),
        ],
        "ReJSON-RL" => vec![ColumnMeta::new("value", "json", ValueKind::Json)],
        "TSDB-TYPE" => vec![
            ColumnMeta::new("timestamp", "integer", ValueKind::Int),
            ColumnMeta::new("value", "double", ValueKind::Float),
        ],
        _ => vec![ColumnMeta::new("value", "string", ValueKind::Text)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_ids() {
        assert_eq!(next_stream_id("1700000000000-0").as_deref(), Some("1700000000000-1"));
        assert_eq!(next_stream_id(&format!("5-{}", u64::MAX)).as_deref(), Some("6-0"));
        assert_eq!(next_stream_id("x"), None);
    }

    #[test]
    fn patterns() {
        assert_eq!(match_pattern(None), None);
        assert_eq!(match_pattern(Some("  ")), None);
        assert_eq!(match_pattern(Some("user:*")).as_deref(), Some("user:*"));
        assert_eq!(match_pattern(Some("abc")).as_deref(), Some("*abc*"));
    }
}
