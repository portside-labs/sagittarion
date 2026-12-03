//! Rendering replies as rows.
//!
//! * nil: one NULL `value`; scalars: one `value` row.
//! * arrays and sets: `(index, value)` rows, nested aggregates as JSON text.
//! * RESP3 maps and the RESP2 replies of commands known to return pairs (HGETALL, CONFIG GET, XINFO
//!   STREAM...): `(field, value)`.
//! * member/score replies (`ZRANGE … WITHSCORES`, `ZPOPMIN`...): `(member, score)`.
//! * stream entries (XRANGE, XREAD): `(id, fields)` / `(stream, id, fields)`.
//! * arrays of maps (XINFO GROUPS, MODULE LIST...): one row per map, a column per key.
//! * SCAN family: the items, and the next cursor as a notice.
//! * INFO: `(section, field, value)`; CLIENT LIST / CLIENT INFO: one column per attribute.

use std::borrow::Cow;
use std::time::Instant;

use redis::Value as RV;
use sag_core::{ColumnBuilder, ColumnMeta, DbError, ExecContext, ValueKind};

use crate::commands;

/// Writes `reply` (the reply to `name args…`, both upper-cased) into `ctx`.
pub fn render(name: &str, args: &[String], reply: RV, ctx: &ExecContext, started: Instant) -> anyhow::Result<()> {
    let reply = unwrap_attr(reply);
    let sub = args.first().map(String::as_str).unwrap_or("");
    match reply {
        RV::ServerError(e) => Err(server_error(e.code(), e.details()).into()),
        RV::Map(pairs) => {
            if matches!(name, "XREAD" | "XREADGROUP") {
                let streams: Vec<(RV, RV)> = pairs;
                write_read_streams(streams, ctx);
            } else {
                write_pairs(pairs.into_iter().map(|(k, v)| (unwrap_attr(k), unwrap_attr(v))).collect(), ctx);
            }
            let _ = started;
            Ok(())
        }
        RV::Array(items) | RV::Set(items) | RV::Push { data: items, .. } => {
            render_array(name, sub, args, items, ctx);
            Ok(())
        }
        scalar => {
            if let Some(text) = scalar_text(&scalar) {
                if name == "INFO" {
                    write_info(&text, ctx);
                    return Ok(());
                }
                if name == "CLIENT" && matches!(sub, "LIST" | "INFO") {
                    write_client_list(&text, ctx);
                    return Ok(());
                }
            }
            write_single(&scalar, ctx);
            Ok(())
        }
    }
}

pub fn server_error(code: &str, detail: Option<&str>) -> DbError {
    let message = match detail {
        Some(d) if !code.is_empty() => format!("{code} {d}"),
        Some(d) => d.to_string(),
        None => code.to_string(),
    };
    let mut e = DbError::new(message);
    if !code.is_empty() {
        e.code = Some(code.to_string());
    }
    e
}

fn unwrap_attr(v: RV) -> RV {
    match v {
        RV::Attribute { data, .. } => unwrap_attr(*data),
        other => other,
    }
}

fn render_array(name: &str, sub: &str, args: &[String], items: Vec<RV>, ctx: &ExecContext) {
    let items: Vec<RV> = items.into_iter().map(unwrap_attr).collect();
    // SCAN family: [cursor, [items]].
    if matches!(name, "SCAN" | "SSCAN" | "HSCAN" | "ZSCAN") && items.len() == 2 && is_array(&items[1]) {
        let mut it = items.into_iter();
        let cursor = it.next().unwrap();
        let list = match it.next().unwrap() {
            RV::Array(v) | RV::Set(v) => v,
            _ => Vec::new(),
        };
        if let Some(c) = scalar_text(&cursor) {
            ctx.notice(if c == "0" {
                "Cursor 0: the scan is complete".to_string()
            } else {
                format!("Next cursor: {c}")
            });
        }
        match name {
            "HSCAN" => write_pairs(flat_pairs(list), ctx),
            "ZSCAN" => write_scores(flat_pairs(list), ctx),
            "SCAN" => write_column(if name == "SCAN" { "key" } else { "member" }, list, ctx),
            _ => write_column("member", list, ctx),
        }
        return;
    }
    if commands::scores_reply(name, args)
        && let Some(pairs) = member_pairs(&items)
    {
        write_scores(pairs, ctx);
        return;
    }
    if commands::entries_reply(name) && items.iter().all(is_entry) {
        write_entries(None, items, ctx);
        return;
    }
    if matches!(name, "XREAD" | "XREADGROUP") && items.iter().all(|i| matches!(i, RV::Array(a) if a.len() == 2)) {
        let streams = items
            .into_iter()
            .filter_map(|i| match i {
                RV::Array(mut a) => {
                    let entries = a.pop()?;
                    let stream = a.pop()?;
                    Some((stream, entries))
                }
                _ => None,
            })
            .collect();
        write_read_streams(streams, ctx);
        return;
    }
    if commands::pairs_reply(name, args) && items.len().is_multiple_of(2) && items.iter().step_by(2).all(is_scalar) {
        write_pairs(flat_pairs(items), ctx);
        return;
    }
    if !items.is_empty() && items.iter().all(|i| matches!(i, RV::Map(_))) {
        let rows: Vec<Vec<(RV, RV)>> = items
            .into_iter()
            .map(|i| match i {
                RV::Map(m) => m,
                _ => Vec::new(),
            })
            .collect();
        write_table(rows, ctx);
        return;
    }
    if commands::table_reply(name, args)
        && !items.is_empty()
        && items.iter().all(|i| matches!(i, RV::Array(a) if a.len() % 2 == 0))
    {
        let rows: Vec<Vec<(RV, RV)>> = items
            .into_iter()
            .map(|i| match i {
                RV::Array(a) => flat_pairs(a),
                _ => Vec::new(),
            })
            .collect();
        write_table(rows, ctx);
        return;
    }
    let _ = sub;
    write_indexed(items, ctx);
}

fn is_array(v: &RV) -> bool {
    matches!(v, RV::Array(_) | RV::Set(_))
}

fn is_scalar(v: &RV) -> bool {
    !matches!(v, RV::Array(_) | RV::Set(_) | RV::Map(_) | RV::Push { .. })
}

/// `[id, [field, value, ...]]` (the field list may be nil for deleted entries).
fn is_entry(v: &RV) -> bool {
    match v {
        RV::Array(a) => a.len() == 2 && is_scalar(&a[0]) && matches!(a[1], RV::Array(_) | RV::Map(_) | RV::Nil),
        _ => false,
    }
}

/// `[a, b, c, d]` → `[(a, b), (c, d)]`.
pub fn flat_pairs(items: Vec<RV>) -> Vec<(RV, RV)> {
    let mut out = Vec::with_capacity(items.len() / 2);
    let mut it = items.into_iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        out.push((unwrap_attr(k), unwrap_attr(v)));
    }
    out
}

/// Member/score pairs, flat (RESP2) or nested (RESP3).
fn member_pairs(items: &[RV]) -> Option<Vec<(RV, RV)>> {
    if items.iter().all(|i| matches!(i, RV::Array(a) if a.len() == 2)) {
        return Some(
            items
                .iter()
                .map(|i| match i {
                    RV::Array(a) => (a[0].clone(), a[1].clone()),
                    _ => unreachable!(),
                })
                .collect(),
        );
    }
    if items.len().is_multiple_of(2) && items.iter().all(is_scalar) {
        return Some(flat_pairs(items.to_vec()));
    }
    None
}

/// Text of a scalar reply, when it is text.
pub fn scalar_text(v: &RV) -> Option<Cow<'_, str>> {
    match v {
        RV::BulkString(b) => Some(String::from_utf8_lossy(b)),
        RV::SimpleString(s) => Some(Cow::Borrowed(s)),
        RV::VerbatimString { text, .. } => Some(Cow::Borrowed(text)),
        RV::Okay => Some(Cow::Borrowed("OK")),
        RV::Int(i) => Some(Cow::Owned(i.to_string())),
        RV::Double(d) => Some(Cow::Owned(sag_core::format::float_to_string(*d))),
        RV::BigNumber(n) => Some(String::from_utf8_lossy(n)),
        _ => None,
    }
}

/// Column kind and type name for a set of values.
fn infer_kind<'a>(values: impl Iterator<Item = &'a RV>) -> (ValueKind, &'static str) {
    let mut ints = 0usize;
    let mut doubles = 0usize;
    let mut bools = 0usize;
    let mut texts = 0usize;
    let mut binary = 0usize;
    let mut other = 0usize;
    for v in values {
        match v {
            RV::Nil => {}
            RV::Int(_) => ints += 1,
            RV::Double(_) => doubles += 1,
            RV::Boolean(_) => bools += 1,
            RV::BulkString(b) => {
                if std::str::from_utf8(b).is_ok() {
                    texts += 1
                } else {
                    binary += 1
                }
            }
            RV::SimpleString(_) | RV::Okay | RV::VerbatimString { .. } | RV::BigNumber(_) => texts += 1,
            _ => other += 1,
        }
    }
    let total = ints + doubles + bools + texts + binary + other;
    if total == 0 {
        (ValueKind::Text, "string")
    } else if ints == total {
        (ValueKind::Int, "integer")
    } else if doubles + ints == total {
        (ValueKind::Float, "double")
    } else if bools == total {
        (ValueKind::Bool, "boolean")
    } else if binary == total {
        (ValueKind::Binary, "binary")
    } else if other == total {
        (ValueKind::Json, "array")
    } else {
        (ValueKind::Text, "string")
    }
}

/// Pushes one reply value into a column: scalars natively, binary bulk strings as bytes, aggregates as JSON.
pub fn push(col: &mut ColumnBuilder, v: &RV, scratch: &mut String) {
    match v {
        RV::Nil => col.push_null(),
        RV::Int(i) => col.push_i64(*i),
        RV::Double(d) => col.push_f64(*d),
        RV::Boolean(b) => col.push_bool(*b),
        RV::BulkString(b) => match std::str::from_utf8(b) {
            Ok(s) => col.push_str(s),
            Err(_) => col.push_bytes(b),
        },
        RV::SimpleString(s) => col.push_str(s),
        RV::Okay => col.push_str("OK"),
        RV::VerbatimString { text, .. } => col.push_str(text),
        RV::BigNumber(n) => col.push_text_bytes(n),
        RV::ServerError(e) => col.push_str(&server_error(e.code(), e.details()).message),
        RV::Attribute { data, .. } => push(col, data, scratch),
        other => {
            scratch.clear();
            json(other, scratch);
            col.push_str(scratch);
        }
    }
}

/// Pushes a score: a double, parsed from text in RESP2.
fn push_score(col: &mut ColumnBuilder, v: &RV) {
    match v {
        RV::Double(d) => col.push_f64(*d),
        RV::Int(i) => col.push_f64(*i as f64),
        other => match scalar_text(other).as_deref().and_then(parse_score) {
            Some(f) => col.push_f64(f),
            None => col.push_null(),
        },
    }
}

pub fn parse_score(s: &str) -> Option<f64> {
    match s.trim() {
        "inf" | "+inf" => Some(f64::INFINITY),
        "-inf" => Some(f64::NEG_INFINITY),
        t => t.parse().ok(),
    }
}

/// Writes a reply value as JSON.
pub fn json(v: &RV, out: &mut String) {
    match v {
        RV::Nil => out.push_str("null"),
        RV::Int(i) => out.push_str(&i.to_string()),
        RV::Double(d) => {
            if d.is_finite() {
                out.push_str(&sag_core::format::float_to_string(*d));
            } else {
                json_str(&d.to_string(), out);
            }
        }
        RV::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        RV::BulkString(b) => json_str(&String::from_utf8_lossy(b), out),
        RV::SimpleString(s) => json_str(s, out),
        RV::Okay => out.push_str("\"OK\""),
        RV::VerbatimString { text, .. } => json_str(text, out),
        RV::BigNumber(n) => out.push_str(&String::from_utf8_lossy(n)),
        RV::Array(items) | RV::Set(items) | RV::Push { data: items, .. } => {
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json(x, out);
            }
            out.push(']');
        }
        RV::Map(pairs) => {
            out.push('{');
            for (i, (k, x)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_str(&key_text(k), out);
                out.push(':');
                json(x, out);
            }
            out.push('}');
        }
        RV::Attribute { data, .. } => json(data, out),
        RV::ServerError(e) => json_str(&server_error(e.code(), e.details()).message, out),
        _ => out.push_str("null"),
    }
}

/// A flat `[field, value, ...]` list as a JSON object (stream entry fields).
fn json_fields(v: &RV, out: &mut String) {
    match v {
        RV::Array(items) if items.len() % 2 == 0 => {
            out.push('{');
            for (i, pair) in items.chunks(2).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_str(&key_text(&pair[0]), out);
                out.push(':');
                json(&pair[1], out);
            }
            out.push('}');
        }
        other => json(other, out),
    }
}

pub fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn key_text(k: &RV) -> Cow<'_, str> {
    scalar_text(k).unwrap_or_else(|| {
        let mut s = String::new();
        json(k, &mut s);
        Cow::Owned(s)
    })
}

fn write_single(v: &RV, ctx: &ExecContext) {
    let (kind, ty) = infer_kind(std::iter::once(v));
    let mut w = ctx.rows(vec![ColumnMeta::new("value", ty, kind)]);
    let mut scratch = String::new();
    push(w.col(0), v, &mut scratch);
    w.end_row();
    w.finish(false);
}

fn write_column(name: &str, items: Vec<RV>, ctx: &ExecContext) {
    let (kind, ty) = infer_kind(items.iter());
    let mut w = ctx.rows(vec![ColumnMeta::new(name, ty, kind)]);
    let mut scratch = String::new();
    let mut more = false;
    for (i, v) in items.iter().enumerate() {
        push(w.col(0), v, &mut scratch);
        if !w.end_row() {
            more = i + 1 < items.len();
            break;
        }
    }
    w.finish(more);
}

fn write_indexed(items: Vec<RV>, ctx: &ExecContext) {
    let (kind, ty) = infer_kind(items.iter());
    let mut w = ctx.rows(vec![ColumnMeta::new("index", "integer", ValueKind::Int), ColumnMeta::new("value", ty, kind)]);
    let mut scratch = String::new();
    let mut more = false;
    for (i, v) in items.iter().enumerate() {
        w.col(0).push_i64(i as i64);
        push(w.col(1), v, &mut scratch);
        if !w.end_row() {
            more = i + 1 < items.len();
            break;
        }
    }
    w.finish(more);
}

fn write_pairs(pairs: Vec<(RV, RV)>, ctx: &ExecContext) {
    let (kind, ty) = infer_kind(pairs.iter().map(|(_, v)| v));
    let mut w = ctx.rows(vec![ColumnMeta::new("field", "string", ValueKind::Text), ColumnMeta::new("value", ty, kind)]);
    let mut scratch = String::new();
    let mut more = false;
    for (i, (k, v)) in pairs.iter().enumerate() {
        push(w.col(0), k, &mut scratch);
        push(w.col(1), v, &mut scratch);
        if !w.end_row() {
            more = i + 1 < pairs.len();
            break;
        }
    }
    w.finish(more);
}

fn write_scores(pairs: Vec<(RV, RV)>, ctx: &ExecContext) {
    let mut w = ctx.rows(vec![
        ColumnMeta::new("member", "string", ValueKind::Text),
        ColumnMeta::new("score", "double", ValueKind::Float),
    ]);
    let mut scratch = String::new();
    let mut more = false;
    for (i, (m, s)) in pairs.iter().enumerate() {
        push(w.col(0), m, &mut scratch);
        push_score(w.col(1), s);
        if !w.end_row() {
            more = i + 1 < pairs.len();
            break;
        }
    }
    w.finish(more);
}

/// Stream entries, optionally with their stream's name.
fn write_entries(stream: Option<&RV>, entries: Vec<RV>, ctx: &ExecContext) {
    let mut cols = Vec::new();
    if stream.is_some() {
        cols.push(ColumnMeta::new("stream", "string", ValueKind::Text));
    }
    cols.push(ColumnMeta::new("id", "stream id", ValueKind::Text));
    cols.push(ColumnMeta::new("fields", "hash", ValueKind::Json));
    let mut w = ctx.rows(cols);
    let mut scratch = String::new();
    let n = entries.len();
    let mut more = false;
    for (i, e) in entries.iter().enumerate() {
        let mut c = 0;
        if let Some(s) = stream {
            push(w.col(0), s, &mut scratch);
            c = 1;
        }
        if let RV::Array(a) = e {
            push(w.col(c), &a[0], &mut scratch);
            if matches!(a.get(1), Some(RV::Nil) | None) {
                w.col(c + 1).push_null();
            } else {
                scratch.clear();
                json_fields(&a[1], &mut scratch);
                w.col(c + 1).push_str(&scratch);
            }
        }
        if !w.end_row() {
            more = i + 1 < n;
            break;
        }
    }
    w.finish(more);
}

/// XREAD replies: per stream, its entries.
fn write_read_streams(streams: Vec<(RV, RV)>, ctx: &ExecContext) {
    let mut w = ctx.rows(vec![
        ColumnMeta::new("stream", "string", ValueKind::Text),
        ColumnMeta::new("id", "stream id", ValueKind::Text),
        ColumnMeta::new("fields", "hash", ValueKind::Json),
    ]);
    let mut scratch = String::new();
    'outer: for (stream, entries) in &streams {
        let RV::Array(entries) = entries else { continue };
        for e in entries {
            let RV::Array(a) = e else { continue };
            if a.len() != 2 {
                continue;
            }
            push(w.col(0), stream, &mut scratch);
            push(w.col(1), &a[0], &mut scratch);
            if matches!(a[1], RV::Nil) {
                w.col(2).push_null();
            } else {
                scratch.clear();
                json_fields(&a[1], &mut scratch);
                w.col(2).push_str(&scratch);
            }
            if !w.end_row() {
                break 'outer;
            }
        }
    }
    w.finish(false);
}

/// One row per map, a column per key (in order of first appearance).
fn write_table(rows: Vec<Vec<(RV, RV)>>, ctx: &ExecContext) {
    let mut names: Vec<String> = Vec::new();
    for r in &rows {
        for (k, _) in r {
            let k = key_text(k);
            if !names.iter().any(|n| *n == k) {
                names.push(k.into_owned());
            }
        }
    }
    let cols: Vec<ColumnMeta> = names
        .iter()
        .map(|n| {
            let (kind, ty) = infer_kind(
                rows.iter().filter_map(|r| r.iter().find(|(k, _)| key_text(k) == n.as_str()).map(|(_, v)| v)),
            );
            ColumnMeta::new(n.clone(), ty, kind)
        })
        .collect();
    let mut w = ctx.rows(cols);
    let mut scratch = String::new();
    let mut more = false;
    for (i, r) in rows.iter().enumerate() {
        let mut filled = vec![false; names.len()];
        for (k, v) in r {
            let k = key_text(k);
            if let Some(c) = names.iter().position(|n| *n == k)
                && !filled[c]
            {
                filled[c] = true;
                push(w.col(c), v, &mut scratch);
            }
        }
        if !w.end_row() {
            more = i + 1 < rows.len();
            break;
        }
    }
    w.finish(more);
}

/// INFO text: `# Section` headers and `field:value` lines.
fn write_info(text: &str, ctx: &ExecContext) {
    let mut w = ctx.rows(vec![
        ColumnMeta::new("section", "string", ValueKind::Text),
        ColumnMeta::new("field", "string", ValueKind::Text),
        ColumnMeta::new("value", "string", ValueKind::Text),
    ]);
    let mut section = "";
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(s) = line.strip_prefix('#') {
            section = s.trim();
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        w.col(0).push_str(section);
        w.col(1).push_str(k);
        w.col(2).push_str(v);
        if !w.end_row() {
            break;
        }
    }
    w.finish(false);
}

/// CLIENT LIST / CLIENT INFO: one line per client of `key=value` attributes.
fn write_client_list(text: &str, ctx: &ExecContext) {
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.trim().is_empty()).collect();
    let mut names: Vec<&str> = Vec::new();
    for l in &lines {
        for attr in l.split(' ') {
            let k = attr.split_once('=').map(|(k, _)| k).unwrap_or(attr);
            if !k.is_empty() && !names.contains(&k) {
                names.push(k);
            }
        }
    }
    let int_cols: Vec<bool> = names
        .iter()
        .map(|n| {
            lines.iter().all(|l| {
                l.split(' ')
                    .find_map(|a| a.split_once('=').filter(|(k, _)| k == n).map(|(_, v)| v))
                    .is_none_or(|v| v.parse::<i64>().is_ok())
            })
        })
        .collect();
    let cols = names
        .iter()
        .zip(&int_cols)
        .map(|(n, int)| {
            if *int {
                ColumnMeta::new(*n, "integer", ValueKind::Int)
            } else {
                ColumnMeta::new(*n, "string", ValueKind::Text)
            }
        })
        .collect();
    let mut w = ctx.rows(cols);
    for l in &lines {
        let mut filled = vec![false; names.len()];
        for attr in l.split(' ') {
            let (k, v) = attr.split_once('=').unwrap_or((attr, ""));
            if let Some(c) = names.iter().position(|n| *n == k) {
                if filled[c] {
                    continue;
                }
                filled[c] = true;
                if int_cols[c] {
                    match v.parse::<i64>() {
                        Ok(i) => w.col(c).push_i64(i),
                        Err(_) => w.col(c).push_null(),
                    }
                } else {
                    w.col(c).push_str(v);
                }
            }
        }
        if !w.end_row() {
            break;
        }
    }
    w.finish(false);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sag_core::{Cell, Outcome, Run};

    use super::*;

    fn run(name: &str, args: &[&str], reply: RV) -> (Vec<String>, Vec<Vec<String>>, Vec<String>) {
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run.clone(), "x");
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        render(name, &args, reply, &ctx, Instant::now()).unwrap();
        let notices = run.notices();
        for o in run.outcomes() {
            if let Outcome::Rows(rs) = o {
                let names = rs.columns.iter().map(|c| c.name.clone()).collect();
                let snap = rs.snapshot();
                let mut rows = Vec::new();
                snap.for_each_row(|_, b, r| {
                    rows.push(
                        (0..b.columns.len())
                            .map(|c| match b.cell(r, c) {
                                Cell::Null => "NULL".to_string(),
                                other => other.to_plain(),
                            })
                            .collect(),
                    )
                });
                return (names, rows, notices);
            }
        }
        panic!("no rows");
    }

    fn bulk(s: &str) -> RV {
        RV::BulkString(s.as_bytes().to_vec())
    }

    #[test]
    fn scalars() {
        let (c, r, _) = run("GET", &["K"], bulk("hello"));
        assert_eq!(c, vec!["value"]);
        assert_eq!(r, vec![vec!["hello"]]);
        let (_, r, _) = run("GET", &["K"], RV::Nil);
        assert_eq!(r, vec![vec!["NULL"]]);
        let (_, r, _) = run("INCR", &["K"], RV::Int(3));
        assert_eq!(r, vec![vec!["3"]]);
        let (_, r, _) = run("SET", &["K", "V"], RV::Okay);
        assert_eq!(r, vec![vec!["OK"]]);
    }

    #[test]
    fn arrays_and_nesting() {
        let (c, r, _) =
            run("LRANGE", &["K", "0", "-1"], RV::Array(vec![bulk("a"), RV::Array(vec![RV::Int(1), RV::Nil])]));
        assert_eq!(c, vec!["index", "value"]);
        assert_eq!(r, vec![vec!["0", "a"], vec!["1", "[1,null]"]]);
    }

    #[test]
    fn pairs_resp2_and_resp3() {
        let (c, r, _) = run("HGETALL", &["H"], RV::Array(vec![bulk("f1"), bulk("v1"), bulk("f2"), bulk("v2")]));
        assert_eq!(c, vec!["field", "value"]);
        assert_eq!(r, vec![vec!["f1", "v1"], vec!["f2", "v2"]]);
        let (c, r, _) = run("HGETALL", &["H"], RV::Map(vec![(bulk("f1"), bulk("v1"))]));
        assert_eq!(c, vec!["field", "value"]);
        assert_eq!(r, vec![vec!["f1", "v1"]]);
        let (_, r, _) = run("CONFIG", &["GET", "MAXMEMORY"], RV::Array(vec![bulk("maxmemory"), bulk("0")]));
        assert_eq!(r, vec![vec!["maxmemory", "0"]]);
    }

    #[test]
    fn scores() {
        let flat = RV::Array(vec![bulk("a"), bulk("1.5"), bulk("b"), bulk("inf")]);
        let (c, r, _) = run("ZRANGE", &["Z", "0", "-1", "WITHSCORES"], flat);
        assert_eq!(c, vec!["member", "score"]);
        assert_eq!(r[0], vec!["a", "1.5"]);
        let nested = RV::Array(vec![RV::Array(vec![bulk("a"), RV::Double(2.0)])]);
        let (_, r, _) = run("ZRANGE", &["Z", "0", "-1", "WITHSCORES"], nested);
        assert_eq!(r, vec![vec!["a", "2.0"]]);
    }

    #[test]
    fn scan_and_entries() {
        let reply = RV::Array(vec![bulk("17"), RV::Array(vec![bulk("k1"), bulk("k2")])]);
        let (c, r, n) = run("SCAN", &["0"], reply);
        assert_eq!(c, vec!["key"]);
        assert_eq!(r.len(), 2);
        assert_eq!(n, vec!["Next cursor: 17"]);
        let entry = RV::Array(vec![bulk("1-0"), RV::Array(vec![bulk("f"), bulk("v")])]);
        let (c, r, _) = run("XRANGE", &["S", "-", "+"], RV::Array(vec![entry]));
        assert_eq!(c, vec!["id", "fields"]);
        assert_eq!(r, vec![vec!["1-0", "{\"f\":\"v\"}"]]);
    }

    #[test]
    fn tables_and_info() {
        let g = |n: &str| RV::Array(vec![bulk("name"), bulk(n), bulk("pending"), RV::Int(0)]);
        let (c, r, _) = run("XINFO", &["GROUPS", "S"], RV::Array(vec![g("a"), g("b")]));
        assert_eq!(c, vec!["name", "pending"]);
        assert_eq!(r, vec![vec!["a", "0"], vec!["b", "0"]]);
        let (c, r, _) = run("INFO", &["SERVER"], bulk("# Server\r\nredis_version:7.2.4\r\nos:Linux\r\n"));
        assert_eq!(c, vec!["section", "field", "value"]);
        assert_eq!(r[0], vec!["Server", "redis_version", "7.2.4"]);
        let (c, r, _) = run("CLIENT", &["LIST"], bulk("id=3 addr=1.2.3.4:5 name= db=0\nid=4 addr=x name=a db=1\n"));
        assert_eq!(c, vec!["id", "addr", "name", "db"]);
        assert_eq!(r[1], vec!["4", "x", "a", "1"]);
    }

    #[test]
    fn binary_values_are_bytes() {
        let (c, r, _) = run("GET", &["K"], RV::BulkString(vec![0xff, 0x00]));
        assert_eq!(c, vec!["value"]);
        assert_eq!(r, vec![vec!["\\xff00"]]);
    }
}
