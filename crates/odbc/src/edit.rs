//! Saving staged edits: parameterized statements in one transaction.

use anyhow::{Context as _, bail};
use sag_core::{Change, DbError, Value};

use crate::ffi::{self, Len, ok};
use crate::handles::Conn;
use crate::meta::Source;
use crate::wide::Buf;

/// The statement for a change with `?` for each value, and the values in order.
pub(crate) fn statement<'a>(src: &Source, change: &'a Change) -> anyhow::Result<(String, Vec<&'a Value>)> {
    let mut params = Vec::new();
    let where_key = |key: &'a [(String, Value)], params: &mut Vec<&'a Value>| -> anyhow::Result<String> {
        if key.is_empty() {
            bail!("{} has no primary key, so its rows cannot be edited through ODBC", src.qualified(change.table()));
        }
        Ok(key
            .iter()
            .map(|(c, v)| {
                if v.is_null() {
                    format!("{} IS NULL", src.ident(c))
                } else {
                    params.push(v);
                    format!("{} = ?", src.ident(c))
                }
            })
            .collect::<Vec<_>>()
            .join(" AND "))
    };
    let sql = match change {
        Change::Update { table, key, values } => {
            if values.is_empty() {
                bail!("an update without values");
            }
            let sets: Vec<String> = values
                .iter()
                .map(|(c, v)| {
                    if *v == Value::Default {
                        format!("{} = DEFAULT", src.ident(c))
                    } else {
                        params.push(v);
                        format!("{} = ?", src.ident(c))
                    }
                })
                .collect();
            let w = where_key(key, &mut params)?;
            format!("UPDATE {} SET {} WHERE {w}", src.qualified(table), sets.join(", "))
        }
        Change::Insert { table, values } => {
            let values: Vec<&(String, Value)> = values.iter().filter(|(_, v)| *v != Value::Default).collect();
            if values.is_empty() {
                format!("INSERT INTO {} DEFAULT VALUES", src.qualified(table))
            } else {
                let cols: Vec<String> = values.iter().map(|(c, _)| src.ident(c)).collect();
                params.extend(values.iter().map(|(_, v)| v));
                let marks = vec!["?"; values.len()].join(", ");
                format!("INSERT INTO {} ({}) VALUES ({marks})", src.qualified(table), cols.join(", "))
            }
        }
        Change::Delete { table, key } => {
            let w = where_key(key, &mut params)?;
            format!("DELETE FROM {} WHERE {w}", src.qualified(table))
        }
    };
    Ok((sql, params))
}

/// A bound parameter's buffer and length/indicator, kept alive until the statement ran.
struct Param {
    buf: Buf,
    ind: Len,
}

fn run(conn: &Conn, sql: &str, values: &[&Value]) -> anyhow::Result<Option<u64>> {
    let st = conn.stmt()?;
    let unit = conn.w.unit;
    let mut params: Vec<Param> = Vec::with_capacity(values.len());
    for (i, v) in values.iter().enumerate() {
        let (c_type, sql_type, size, p) = match v {
            Value::Int(n) => (ffi::SQL_C_SBIGINT, ffi::SQL_BIGINT, 19, fixed(&n.to_ne_bytes())),
            Value::UInt(n) => (ffi::SQL_C_UBIGINT, ffi::SQL_BIGINT, 20, fixed(&n.to_ne_bytes())),
            Value::Float(f) => (ffi::SQL_C_DOUBLE, ffi::SQL_DOUBLE, 15, fixed(&f.to_ne_bytes())),
            Value::Bool(b) => (ffi::SQL_C_BIT, ffi::SQL_BIT, 1, fixed(&[*b as u8])),
            Value::Text(s) => {
                let mut e = conn.w.encode(s);
                let bytes = e.units * unit;
                let mut buf = Buf::new(bytes + unit);
                // SAFETY: both buffers hold at least `bytes` bytes.
                unsafe { std::ptr::copy_nonoverlapping(e.ptr().cast::<u8>(), buf.ptr().cast::<u8>(), bytes) };
                let (c_type, t) = match (conn.narrow(), e.units > 4000) {
                    (true, true) => (ffi::SQL_C_CHAR, ffi::SQL_LONGVARCHAR),
                    (true, false) => (ffi::SQL_C_CHAR, ffi::SQL_VARCHAR),
                    (false, true) => (ffi::SQL_C_WCHAR, ffi::SQL_WLONGVARCHAR),
                    (false, false) => (ffi::SQL_C_WCHAR, ffi::SQL_WVARCHAR),
                };
                (c_type, t, e.units.max(1), Param { buf, ind: bytes as Len })
            }
            Value::Bytes(b) => {
                let mut buf = Buf::new(b.len());
                // SAFETY: the buffer holds at least `b.len()` bytes.
                unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), buf.ptr().cast::<u8>(), b.len()) };
                let t = if b.len() > 8000 { ffi::SQL_LONGVARBINARY } else { ffi::SQL_VARBINARY };
                (ffi::SQL_C_BINARY, t, b.len().max(1), Param { buf, ind: b.len() as Len })
            }
            Value::Null | Value::Default => {
                (ffi::SQL_C_CHAR, ffi::SQL_VARCHAR, 1, Param { buf: Buf::new(8), ind: ffi::SQL_NULL_DATA })
            }
        };
        let buf_len = p.buf.len() as Len;
        params.push(p);
        let last = params.last_mut().expect("pushed");
        // SAFETY: `params` is fully allocated before execution (capacity reserved: no reallocation moves
        // the buffers or indicators) and outlives the statement's execution below.
        let rc = unsafe {
            (st.api.SQLBindParameter)(
                st.h,
                (i + 1) as u16,
                ffi::SQL_PARAM_INPUT,
                c_type,
                sql_type,
                size,
                0,
                last.buf.ptr(),
                buf_len,
                &mut last.ind,
            )
        };
        st.check(rc, "binding a value")?;
    }
    let rc = st.exec_direct(sql);
    if rc == ffi::SQL_NO_DATA {
        return Ok(Some(0));
    }
    if !ok(rc) {
        st.check(rc, "saving a change")?;
    }
    let n = st.row_count();
    drop(st);
    drop(params);
    Ok(n)
}

fn fixed(bytes: &[u8]) -> Param {
    let mut buf = Buf::new(8);
    // SAFETY: at most 8 bytes into an 8-byte buffer.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.ptr().cast::<u8>(), bytes.len()) };
    Param { buf, ind: 0 }
}

/// Applies `changes` in one transaction (when the source has transactions); every update and delete
/// must touch exactly one row, or everything is rolled back.
pub(crate) fn apply(conn: &mut Conn, src: &Source, changes: &[Change]) -> anyhow::Result<u64> {
    let stmts = changes.iter().map(|c| statement(src, c)).collect::<anyhow::Result<Vec<_>>>()?;
    let tx = src.transactions;
    if tx {
        conn.set_autocommit(false)?;
    }
    let result = (|| -> anyhow::Result<()> {
        for (i, ((sql, values), change)) in stmts.iter().zip(changes).enumerate() {
            let n = run(conn, sql, values).with_context(|| format!("change {}: {sql}", i + 1))?;
            if !matches!(change, Change::Insert { .. }) && n != Some(1) {
                let what = n.map_or("an unknown number of".to_string(), |n| n.to_string());
                let saved = if tx { "nothing was saved" } else { "earlier changes were saved (no transactions)" };
                return Err(DbError::new(format!(
                    "change {} affected {what} rows instead of 1, {saved}: {sql}",
                    i + 1
                ))
                .into());
            }
        }
        Ok(())
    })();
    if tx {
        let end = conn.end_tran(result.is_ok());
        let restore = conn.set_autocommit(true);
        result?;
        end?;
        restore?;
    } else {
        result?;
    }
    Ok(changes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::Naming;
    use sag_core::TableRef;

    fn src() -> Source {
        Source {
            naming: Naming::Schemas,
            quote: Some("\"".into()),
            escape: None,
            catalog_sep: ".".into(),
            current_catalog: None,
            user: None,
            dbms: "X".into(),
            dbms_ver: String::new(),
            driver: String::new(),
            driver_ver: String::new(),
            transactions: true,
            procedures: false,
            read_only: false,
        }
    }

    #[test]
    fn builds_parameterized_statements() {
        let t = TableRef::new(Some("s"), "t");
        let c = Change::Update {
            table: t.clone(),
            key: vec![("id".into(), Value::Int(1)), ("k".into(), Value::Null)],
            values: vec![("a".into(), Value::Text("x".into())), ("b".into(), Value::Default)],
        };
        let (sql, p) = statement(&src(), &c).unwrap();
        assert_eq!(sql, "UPDATE \"s\".\"t\" SET \"a\" = ?, \"b\" = DEFAULT WHERE \"id\" = ? AND \"k\" IS NULL");
        assert_eq!(p, vec![&Value::Text("x".into()), &Value::Int(1)]);
        let c = Change::Insert { table: t.clone(), values: vec![("a".into(), Value::Default)] };
        assert_eq!(statement(&src(), &c).unwrap().0, "INSERT INTO \"s\".\"t\" DEFAULT VALUES");
        let c = Change::Delete { table: t.clone(), key: vec![] };
        assert!(statement(&src(), &c).is_err());
    }
}
