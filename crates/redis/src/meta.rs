//! Sidebar metadata: databases from `INFO keyspace`, keys by `SCAN`, key details.

use redis::Value as RV;
use sag_core::{
    Catalog, ColumnInfo, ListRequest, ObjectKind, ObjectSummary, SchemaSummary, TableDetails, TableRef, format,
};

use crate::browse::{browse_columns, key_type};
use crate::reply::scalar_text;
use crate::{RedisDriver, db_of, schema_name};

/// Keys listed when the request sets no limit.
const DEFAULT_LIMIT: usize = 5_000;
const SCAN_COUNT: usize = 1_000;

/// `db0:keys=12,expires=0,avg_ttl=0` lines → `(index, keys)`.
pub fn parse_keyspace(info: &str) -> Vec<(i64, u64)> {
    let mut out = Vec::new();
    for line in info.lines() {
        let line = line.trim_end_matches('\r');
        let Some((db, rest)) = line.split_once(':') else { continue };
        let Some(n) = db.strip_prefix("db").and_then(|n| n.parse::<i64>().ok()) else { continue };
        let keys =
            rest.split(',').find_map(|kv| kv.strip_prefix("keys=")).and_then(|k| k.parse::<u64>().ok()).unwrap_or(0);
        out.push((n, keys));
    }
    out
}

pub async fn catalog(drv: &RedisDriver) -> anyhow::Result<Catalog> {
    let info = drv.meta_query(drv.configured_db, redis::cmd("INFO").arg("keyspace")).await?;
    let text = scalar_text(&info).map(|s| s.into_owned()).unwrap_or_default();
    let mut dbs = parse_keyspace(&text);
    for d in [drv.configured_db, drv.current_db()] {
        if !dbs.iter().any(|(n, _)| *n == d) {
            dbs.push((d, 0));
        }
    }
    dbs.sort_by_key(|(n, _)| *n);
    Ok(Catalog {
        schemas: dbs
            .into_iter()
            .map(|(n, keys)| SchemaSummary {
                name: schema_name(n),
                counts: vec![(ObjectKind::Key, Some(keys))],
                system: false,
            })
            .collect(),
        default_schema: Some(schema_name(drv.current_db())),
        flat: false,
    })
}

pub async fn list_objects(drv: &RedisDriver, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
    if req.kind.is_some_and(|k| k != ObjectKind::Key) {
        return Ok(Vec::new());
    }
    let db = db_of(drv, req.schema.as_deref())?;
    let schema = schema_name(db);
    let pattern = crate::browse::match_pattern(req.filter.as_deref()).unwrap_or_else(|| "*".into());
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT);
    let conn = drv.meta(db).await?;
    let mut out: Vec<ObjectSummary> = Vec::new();
    let mut cursor = String::from("0");
    loop {
        let mut c = conn.clone();
        let reply: RV = redis::cmd("SCAN")
            .arg(&cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(SCAN_COUNT)
            .query_async(&mut c)
            .await
            .map_err(crate::redis_err)?;
        let RV::Array(mut parts) = reply else { break };
        if parts.len() != 2 {
            break;
        }
        let keys = match parts.pop().unwrap() {
            RV::Array(k) | RV::Set(k) => k,
            _ => Vec::new(),
        };
        cursor = scalar_text(&parts[0]).map(|s| s.into_owned()).unwrap_or_else(|| "0".into());
        let keys: Vec<Vec<u8>> = keys
            .into_iter()
            .filter_map(|k| match k {
                RV::BulkString(b) => Some(b),
                RV::SimpleString(s) => Some(s.into_bytes()),
                _ => None,
            })
            .take(limit.saturating_sub(out.len()))
            .collect();
        if !keys.is_empty() {
            // Types in one round trip per batch.
            let mut pipe = redis::pipe();
            for k in &keys {
                pipe.cmd("TYPE").arg(k.as_slice());
            }
            let mut c = conn.clone();
            let types: Vec<RV> = pipe.query_async(&mut c).await.map_err(crate::redis_err)?;
            for (k, t) in keys.iter().zip(types.iter()) {
                let mut o = ObjectSummary::new(ObjectKind::Key, Some(&schema), String::from_utf8_lossy(k).into_owned());
                o.detail = scalar_text(t).map(|s| s.into_owned());
                out.push(o);
            }
        }
        if cursor == "0" || out.len() >= limit {
            break;
        }
    }
    out.sort_by(|a, b| sag_core::natural_cmp(&a.name, &b.name));
    Ok(out)
}

pub async fn table_details(drv: &RedisDriver, table: &TableRef) -> anyhow::Result<TableDetails> {
    let db = db_of(drv, table.schema.as_deref())?;
    let key = table.name.as_str();
    let ty = key_type(drv, db, key).await?;
    let mut extra = vec![("Type".to_string(), ty.clone())];
    let conn = drv.meta(db).await?;
    let mut pipe = redis::pipe();
    pipe.cmd("PTTL").arg(key).cmd("OBJECT").arg("ENCODING").arg(key).cmd("MEMORY").arg("USAGE").arg(key);
    let len_cmd = match ty.as_str() {
        "hash" => Some("HLEN"),
        "list" => Some("LLEN"),
        "set" => Some("SCARD"),
        "zset" => Some("ZCARD"),
        "stream" => Some("XLEN"),
        "string" => Some("STRLEN"),
        _ => None,
    };
    if let Some(c) = len_cmd {
        pipe.cmd(c).arg(key);
    }
    // Each reply on its own: MEMORY USAGE or OBJECT may be disabled on managed servers.
    let mut c = conn.clone();
    let replies: Vec<RV> = match pipe.query_async::<Vec<RV>>(&mut c).await {
        Ok(r) => r,
        Err(_) => {
            let mut v = Vec::new();
            for cmd in pipe.cmd_iter() {
                let mut c = conn.clone();
                v.push(cmd.query_async::<RV>(&mut c).await.unwrap_or(RV::Nil));
            }
            v
        }
    };
    let int = |v: Option<&RV>| match v {
        Some(RV::Int(n)) => Some(*n),
        Some(other) => scalar_text(other).and_then(|s| s.parse::<i64>().ok()),
        None => None,
    };
    if let Some(enc) = replies.get(1).and_then(scalar_text) {
        extra.push(("Encoding".to_string(), enc.into_owned()));
    }
    match int(replies.first()) {
        Some(-1) => extra.push(("TTL".to_string(), "no expiry".to_string())),
        Some(ms) if ms >= 0 => {
            extra.push(("TTL".to_string(), format::duration(std::time::Duration::from_millis(ms as u64))))
        }
        _ => {}
    }
    if let Some(m) = int(replies.get(2)).filter(|m| *m >= 0) {
        extra.push(("Memory".to_string(), format::bytes(m as u64)));
    }
    let length = len_cmd.and_then(|_| int(replies.get(3))).map(|n| n.max(0) as u64);
    if let Some(n) = length {
        let label = if ty == "string" { "Length (bytes)" } else { "Length" };
        extra.push((label.to_string(), format::group_digits(n)));
    }
    let columns = browse_columns(&ty)
        .into_iter()
        .map(|c| ColumnInfo {
            name: c.name,
            data_type: c.type_name,
            kind: c.kind,
            nullable: false,
            ..Default::default()
        })
        .collect();
    Ok(TableDetails {
        table: TableRef { catalog: None, schema: Some(schema_name(db)), name: key.to_string() },
        kind: Some(ObjectKind::Key),
        columns,
        row_estimate: if ty == "string" || ty == "ReJSON-RL" { Some(1) } else { length },
        extra,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyspace() {
        let info = "# Keyspace\r\ndb0:keys=12,expires=1,avg_ttl=0\r\ndb3:keys=1,expires=0,avg_ttl=0,subexpiry=0\r\n";
        assert_eq!(parse_keyspace(info), vec![(0, 12), (3, 1)]);
        assert_eq!(parse_keyspace(""), vec![]);
    }
}
