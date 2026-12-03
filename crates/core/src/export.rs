//! Streaming export and copy formats.

use std::io::{self, Write};

use serde::{Deserialize, Serialize};

use crate::dialect::Dialect;
use crate::result::{ColumnMeta, Snapshot};
use crate::schema::TableRef;
use crate::value::{Cell, Value, ValueKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportFormat {
    Csv,
    Tsv,
    Json,
    JsonLines,
    Sql,
    Markdown,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 6] = [
        ExportFormat::Csv,
        ExportFormat::Tsv,
        ExportFormat::Json,
        ExportFormat::JsonLines,
        ExportFormat::Sql,
        ExportFormat::Markdown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Csv => "CSV",
            ExportFormat::Tsv => "TSV",
            ExportFormat::Json => "JSON",
            ExportFormat::JsonLines => "JSON Lines",
            ExportFormat::Sql => "SQL INSERT",
            ExportFormat::Markdown => "Markdown",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Tsv => "tsv",
            ExportFormat::Json => "json",
            ExportFormat::JsonLines => "jsonl",
            ExportFormat::Sql => "sql",
            ExportFormat::Markdown => "md",
        }
    }
}

/// What to write: which columns (indices into the result), which rows (row numbers, in order).
pub struct ExportSpec<'a> {
    pub format: ExportFormat,
    pub columns: &'a [ColumnMeta],
    pub column_indices: &'a [usize],
    pub header: bool,
    /// Table name for SQL INSERT.
    pub table: TableRef,
    pub dialect: Dialect,
}

/// Writes rows in the spec's format. Returns the number of rows written.
pub fn write<W: Write>(
    out: &mut W,
    spec: &ExportSpec<'_>,
    snapshot: &Snapshot,
    rows: impl Iterator<Item = u64>,
) -> io::Result<u64> {
    let cols = spec.column_indices;
    let names: Vec<&str> = cols.iter().map(|&c| spec.columns[c].name.as_str()).collect();
    let mut n = 0u64;
    match spec.format {
        ExportFormat::Csv | ExportFormat::Tsv => {
            let sep = if spec.format == ExportFormat::Csv { b',' } else { b'\t' };
            if spec.header {
                for (i, name) in names.iter().enumerate() {
                    if i > 0 {
                        out.write_all(&[sep])?;
                    }
                    write_delimited(out, name, sep)?;
                }
                out.write_all(b"\n")?;
            }
            for r in rows {
                for (i, &c) in cols.iter().enumerate() {
                    if i > 0 {
                        out.write_all(&[sep])?;
                    }
                    match snapshot.cell(r, c) {
                        Cell::Null => {}
                        Cell::Text(s) => write_delimited(out, s, sep)?,
                        other => write_delimited(out, &other.to_plain(), sep)?,
                    }
                }
                out.write_all(b"\n")?;
                n += 1;
            }
        }
        ExportFormat::Json | ExportFormat::JsonLines => {
            let lines = spec.format == ExportFormat::JsonLines;
            let keys: Vec<String> = names.iter().map(|k| serde_json::to_string(k).unwrap()).collect();
            if !lines {
                out.write_all(b"[")?;
            }
            for r in rows {
                if !lines {
                    out.write_all(if n == 0 { b"\n  " } else { b",\n  " })?;
                }
                out.write_all(b"{")?;
                for (i, &c) in cols.iter().enumerate() {
                    if i > 0 {
                        out.write_all(b", ")?;
                    }
                    out.write_all(keys[i].as_bytes())?;
                    out.write_all(b": ")?;
                    write_json_value(out, snapshot.cell(r, c), spec.columns[c].kind)?;
                }
                out.write_all(b"}")?;
                if lines {
                    out.write_all(b"\n")?;
                }
                n += 1;
            }
            if !lines {
                out.write_all(if n == 0 { b"]\n" } else { b"\n]\n" })?;
            }
        }
        ExportFormat::Sql => {
            let d = if spec.dialect.is_sql() { spec.dialect } else { Dialect::Postgres };
            let table = d.qualified(&spec.table);
            let col_list: Vec<String> = names.iter().map(|c| d.ident(c)).collect();
            let prefix = format!("INSERT INTO {table} ({}) VALUES (", col_list.join(", "));
            for r in rows {
                out.write_all(prefix.as_bytes())?;
                for (i, &c) in cols.iter().enumerate() {
                    if i > 0 {
                        out.write_all(b", ")?;
                    }
                    let cell = snapshot.cell(r, c);
                    let lit = match (cell, spec.columns[c].kind) {
                        // Exact numerics kept as text go out unquoted.
                        (Cell::Text(s), ValueKind::Decimal | ValueKind::Int) if is_number(s) => s.to_string(),
                        _ => d.literal(&cell.to_value()),
                    };
                    out.write_all(lit.as_bytes())?;
                }
                out.write_all(b");\n")?;
                n += 1;
            }
        }
        ExportFormat::Markdown => {
            out.write_all(b"|")?;
            for name in &names {
                write!(out, " {} |", md_escape(name))?;
            }
            out.write_all(b"\n|")?;
            for &c in cols {
                out.write_all(if spec.columns[c].kind.is_numeric() { b" ---: |" } else { b" --- |" })?;
            }
            out.write_all(b"\n")?;
            for r in rows {
                out.write_all(b"|")?;
                for &c in cols {
                    let cell = snapshot.cell(r, c);
                    let text = if cell.is_null() { "NULL".to_string() } else { cell.to_plain() };
                    write!(out, " {} |", md_escape(&text))?;
                }
                out.write_all(b"\n")?;
                n += 1;
            }
        }
    }
    Ok(n)
}

/// The same, into a string (for the clipboard).
pub fn to_string(spec: &ExportSpec<'_>, snapshot: &Snapshot, rows: impl Iterator<Item = u64>) -> String {
    let mut buf = Vec::new();
    let _ = write(&mut buf, spec, snapshot, rows);
    String::from_utf8(buf).unwrap_or_default()
}

fn is_number(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.parse::<f64>().is_ok()
        && !t.eq_ignore_ascii_case("nan")
        && !t.to_ascii_lowercase().contains("inf")
}

fn write_delimited<W: Write>(out: &mut W, s: &str, sep: u8) -> io::Result<()> {
    if sep == b'\t' {
        // TSV: no quoting; tabs and newlines become escapes.
        if s.bytes().any(|b| b == b'\t' || b == b'\n' || b == b'\r' || b == b'\\') {
            let e = s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n").replace('\r', "\\r");
            return out.write_all(e.as_bytes());
        }
        return out.write_all(s.as_bytes());
    }
    let needs =
        s.bytes().any(|b| b == sep || b == b'"' || b == b'\n' || b == b'\r') || s.starts_with(' ') || s.ends_with(' ');
    if needs {
        out.write_all(b"\"")?;
        out.write_all(s.replace('"', "\"\"").as_bytes())?;
        out.write_all(b"\"")
    } else {
        out.write_all(s.as_bytes())
    }
}

fn write_json_value<W: Write>(out: &mut W, c: Cell<'_>, kind: ValueKind) -> io::Result<()> {
    match c {
        Cell::Null => out.write_all(b"null"),
        Cell::Bool(b) => out.write_all(if b { b"true" } else { b"false" }),
        Cell::Int(i) => write!(out, "{i}"),
        Cell::UInt(u) => write!(out, "{u}"),
        Cell::Float(f) => {
            if f.is_finite() {
                out.write_all(crate::format::float_to_string(f).as_bytes())
            } else {
                out.write_all(serde_json::to_string(&crate::format::float_to_string(f)).unwrap().as_bytes())
            }
        }
        Cell::Text(s) => {
            // JSON columns are embedded as JSON when they parse.
            if kind == ValueKind::Json
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(s)
            {
                return out.write_all(serde_json::to_string(&v).unwrap().as_bytes());
            }
            out.write_all(serde_json::to_string(s).unwrap().as_bytes())
        }
        Cell::Bytes(b) => {
            use base64::Engine;
            out.write_all(
                serde_json::to_string(&base64::engine::general_purpose::STANDARD.encode(b)).unwrap().as_bytes(),
            )
        }
    }
}

fn md_escape(s: &str) -> String {
    crate::format::one_line(s, 10_000).replace('|', "\\|")
}

/// Rows as JSON objects (for "copy row as JSON").
pub fn rows_as_json(columns: &[ColumnMeta], indices: &[usize], rows: &[Vec<Value>]) -> String {
    let objs: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let mut m = serde_json::Map::new();
            for &c in indices {
                let v = &r[c];
                let j = match v {
                    Value::Null | Value::Default => serde_json::Value::Null,
                    Value::Bool(b) => (*b).into(),
                    Value::Int(i) => (*i).into(),
                    Value::UInt(u) => (*u).into(),
                    Value::Float(f) => serde_json::Number::from_f64(*f)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null),
                    Value::Text(s) if columns[c].kind == ValueKind::Json => {
                        serde_json::from_str(s).unwrap_or_else(|_| serde_json::Value::String(s.clone()))
                    }
                    Value::Text(s) => serde_json::Value::String(s.clone()),
                    Value::Bytes(b) => serde_json::Value::String(crate::format::bytes_to_hex(b)),
                };
                m.insert(columns[c].name.clone(), j);
            }
            serde_json::Value::Object(m)
        })
        .collect();
    let v = if objs.len() == 1 { objs.into_iter().next().unwrap() } else { serde_json::Value::Array(objs) };
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::ResultSet;

    fn data() -> std::sync::Arc<ResultSet> {
        ResultSet::from_rows(
            "q",
            vec![
                ColumnMeta::new("id", "int", ValueKind::Int),
                ColumnMeta::text("name"),
                ColumnMeta::new("j", "json", ValueKind::Json),
            ],
            vec![
                vec![Value::Int(1), Value::Text("a,b".into()), Value::Text("{\"x\":1}".into())],
                vec![Value::Int(2), Value::Null, Value::Null],
            ],
        )
    }

    fn spec<'a>(rs: &'a ResultSet, f: ExportFormat, idx: &'a [usize]) -> ExportSpec<'a> {
        ExportSpec {
            format: f,
            columns: &rs.columns,
            column_indices: idx,
            header: true,
            table: TableRef::bare("t"),
            dialect: Dialect::Postgres,
        }
    }

    #[test]
    fn csv() {
        let rs = data();
        let idx = [0, 1];
        let s = to_string(&spec(&rs, ExportFormat::Csv, &idx), &rs.snapshot(), 0..2);
        assert_eq!(s, "id,name\n1,\"a,b\"\n2,\n");
    }

    #[test]
    fn json() {
        let rs = data();
        let idx = [0, 1, 2];
        let s = to_string(&spec(&rs, ExportFormat::Json, &idx), &rs.snapshot(), 0..2);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v[0]["j"]["x"], 1);
        assert_eq!(v[1]["name"], serde_json::Value::Null);
    }

    #[test]
    fn sql() {
        let rs = data();
        let idx = [0, 1];
        let s = to_string(&spec(&rs, ExportFormat::Sql, &idx), &rs.snapshot(), 0..1);
        assert_eq!(s, "INSERT INTO t (id, name) VALUES (1, 'a,b');\n");
    }
}
