//! Hrana over HTTP (protocol versions 2 and 3): request and response shapes, the HTTP client, and the decoder
//! that writes rows straight from the JSON into a [`RowWriter`].
//!
//! Reference: <https://github.com/tursodatabase/libsql/blob/main/docs/HRANA_3_SPEC.md>.
//!
//! * `POST /v3/pipeline` (or `/v2/pipeline`) runs a list of requests on a stream. The `baton` returned by
//!   the server must be sent with the next request to stay on the same stream (same SQLite connection, so
//!   transactions span requests). Streams expire after ~10 s without a request.
//! * `POST /v3/cursor` runs a batch and answers with newline-delimited JSON: a header line with the baton,
//!   then `step_begin`, `row`..., `step_end` / `step_error` entries. Rows arrive while the server produces
//!   them, which is what lets the app show the first rows of a million-row result immediately.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use bytes::Bytes;
use sag_core::{ColumnBuilder, ColumnMeta, DbError, ExecContext, RowWriter, Value, ValueKind};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

// ---------------------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct Stmt<'a> {
    pub sql: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<Arg<'a>>,
    pub want_rows: bool,
}

impl<'a> Stmt<'a> {
    pub fn new(sql: &'a str) -> Self {
        Stmt { sql, args: Vec::new(), want_rows: true }
    }

    pub fn with_args(sql: &'a str, args: Vec<Arg<'a>>) -> Self {
        Stmt { sql, args, want_rows: true }
    }
}

/// A positional statement argument.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Arg<'a> {
    Text { value: &'a str },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request<'a> {
    Execute { stmt: Stmt<'a> },
    Batch { batch: Batch<'a> },
    GetAutocommit,
    Close,
}

#[derive(Debug, Serialize)]
pub struct Batch<'a> {
    pub steps: Vec<BatchStep<'a>>,
}

#[derive(Debug, Serialize)]
pub struct BatchStep<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<Condition>,
    pub stmt: Stmt<'a>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Condition {
    Ok {
        step: u32,
    },
    /// Hrana 3: true when the stream's connection is outside a transaction.
    IsAutocommit,
}

#[derive(Debug, Serialize)]
pub struct PipelineRequest<'a> {
    pub baton: Option<&'a str>,
    pub requests: Vec<Request<'a>>,
}

#[derive(Debug, Serialize)]
pub struct CursorRequest<'a> {
    pub baton: Option<&'a str>,
    pub batch: Batch<'a>,
}

// ---------------------------------------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct HranaError {
    pub message: String,
    #[serde(default)]
    pub code: Option<String>,
}

impl HranaError {
    /// The error as a [`DbError`], with the position of a parse error when sqld names one (`L1:6`).
    pub fn to_db_error(&self, sql: &str) -> DbError {
        let (message, offset) = split_offset(&self.message);
        let mut e = DbError::new(clean_message(message));
        e.code = self.code.clone();
        e.position = match offset {
            Some(o) => offset_position(sql, o),
            None => parse_position(message, sql),
        };
        e
    }
}

/// sqld prefixes errors with where they came from (`SQLite error: `, `SQL input error: `); the code already
/// says that.
fn clean_message(m: &str) -> String {
    let m = m.strip_prefix("SQLite error: ").unwrap_or(m);
    let m = m.strip_prefix("SQL input error: ").unwrap_or(m);
    m.to_string()
}

/// `no such column: x (at offset 12)` → the message without the suffix, and the byte offset.
fn split_offset(m: &str) -> (&str, Option<usize>) {
    if let Some(i) = m.rfind(" (at offset ") {
        let rest = &m[i + " (at offset ".len()..];
        if let Some(n) = rest.strip_suffix(')').and_then(|n| n.parse().ok()) {
            return (&m[..i], Some(n));
        }
    }
    (m, None)
}

/// A 0-based byte offset into `sql` → 1-based character position.
fn offset_position(sql: &str, offset: usize) -> Option<usize> {
    if offset > sql.len() {
        return None;
    }
    let mut o = offset;
    while !sql.is_char_boundary(o) {
        o -= 1;
    }
    Some(sql[..o].chars().count() + 1)
}

/// `syntax error around L2:7` → 1-based character position of line 2, column 7 in `sql`.
pub fn parse_position(message: &str, sql: &str) -> Option<usize> {
    let i = message.find(" L")?;
    let rest = &message[i + 2..];
    let colon = rest.find(':')?;
    let line: usize = rest[..colon].parse().ok()?;
    let col_digits: String = rest[colon + 1..].chars().take_while(|c| c.is_ascii_digit()).collect();
    let col: usize = col_digits.parse().ok()?;
    if line == 0 {
        return None;
    }
    let mut chars_before = 0usize;
    for (n, l) in sql.split('\n').enumerate() {
        if n + 1 == line {
            let col = col.max(1).min(l.chars().count().max(1));
            return Some(chars_before + col);
        }
        chars_before += l.chars().count() + 1;
    }
    None
}

#[derive(Debug, Deserialize)]
pub struct PipelineResponse<'a> {
    #[serde(default)]
    pub baton: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(borrow)]
    pub results: Vec<StreamResult<'a>>,
}

/// `{"type": "ok", "response": ...}` or `{"type": "error", "error": ...}`. Kept as a plain struct (not a tagged
/// enum) so the raw rows inside can be borrowed without buffering.
#[derive(Debug, Deserialize)]
pub struct StreamResult<'a> {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(borrow, default)]
    pub response: Option<StreamResponse<'a>>,
    #[serde(default)]
    pub error: Option<HranaError>,
}

impl<'a> StreamResult<'a> {
    pub fn into_response(self) -> Result<StreamResponse<'a>, HranaError> {
        match (self.response, self.error) {
            (Some(r), _) if self.ty == "ok" => Ok(r),
            (_, Some(e)) => Err(e),
            _ => Err(HranaError { message: format!("unexpected stream result `{}`", self.ty), code: None }),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct StreamResponse<'a> {
    /// `StmtResult` for `execute`, `BatchResult` for `batch`.
    #[serde(borrow, default)]
    pub result: Option<&'a RawValue>,
    #[serde(default)]
    pub is_autocommit: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Col {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub decltype: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct StmtResult<'a> {
    #[serde(default)]
    pub cols: Vec<Col>,
    #[serde(borrow)]
    pub rows: &'a RawValue,
    #[serde(default)]
    pub affected_row_count: u64,
}

/// Only the counts of a statement result (batch steps in `apply`).
#[derive(Debug, Deserialize)]
pub struct StmtSummary {
    #[serde(default)]
    pub affected_row_count: u64,
}

#[derive(Debug, Deserialize)]
pub struct BatchResult {
    #[serde(default)]
    pub step_results: Vec<Option<StmtSummary>>,
    #[serde(default)]
    pub step_errors: Vec<Option<HranaError>>,
}

/// An owned value, for metadata queries.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum HValue {
    Null,
    Integer {
        value: IntText,
    },
    Float {
        #[serde(default)]
        value: Option<f64>,
    },
    Text {
        value: String,
    },
    Blob {
        base64: String,
    },
}

/// Integers travel as strings (`"value": "123"`); accept numbers too.
#[derive(Debug)]
struct IntText(String);

impl<'de> Deserialize<'de> for IntText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Scalar::deserialize(d)? {
            Scalar::Str(s) => Ok(IntText(s.into_owned())),
            Scalar::I64(i) => Ok(IntText(i.to_string())),
            Scalar::U64(u) => Ok(IntText(u.to_string())),
            Scalar::F64(f) => Ok(IntText(f.to_string())),
            _ => Ok(IntText(String::new())),
        }
    }
}

impl HValue {
    fn into_value(self) -> Value {
        match self {
            HValue::Null => Value::Null,
            HValue::Integer { value } => match value.0.parse::<i64>() {
                Ok(i) => Value::Int(i),
                Err(_) => Value::Text(value.0),
            },
            HValue::Float { value } => value.map(Value::Float).unwrap_or(Value::Null),
            HValue::Text { value } => Value::Text(value),
            HValue::Blob { base64 } => B64.decode(base64.as_bytes()).map(Value::Bytes).unwrap_or(Value::Null),
        }
    }
}

/// Rows of a result as owned values.
pub fn owned_rows(rows: &RawValue) -> serde_json::Result<Vec<Vec<Value>>> {
    let rows: Vec<Vec<HValue>> = serde_json::from_str(rows.get())?;
    Ok(rows.into_iter().map(|r| r.into_iter().map(HValue::into_value).collect()).collect())
}

/// Base64 as sqld writes it (no padding), accepting padding too.
const B64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

// ---------------------------------------------------------------------------------------------------------
// Streaming row decoder
// ---------------------------------------------------------------------------------------------------------

/// Any JSON scalar, borrowing strings from the input when they contain no escapes.
#[derive(Debug)]
enum Scalar<'de> {
    Absent,
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(Cow<'de, str>),
}

impl<'de> Deserialize<'de> for Scalar<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Scalar<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON scalar")
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(Scalar::Null)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(Scalar::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(Scalar::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Scalar::I64(v))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Scalar::U64(v))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(Scalar::F64(v))
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(Scalar::Str(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Scalar::Str(Cow::Owned(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(Scalar::Str(Cow::Owned(v)))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Unknown,
    Null,
    Integer,
    Float,
    Text,
    Blob,
}

impl<'de> Deserialize<'de> for Ty {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Ty;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Hrana value type")
            }
            fn visit_str<E>(self, v: &str) -> Result<Ty, E> {
                Ok(match v {
                    "null" => Ty::Null,
                    "integer" => Ty::Integer,
                    "float" => Ty::Float,
                    "text" => Ty::Text,
                    "blob" => Ty::Blob,
                    _ => Ty::Unknown,
                })
            }
        }
        d.deserialize_str(V)
    }
}

enum Key {
    Type,
    Value,
    Base64,
    Other,
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Key;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a field name")
            }
            fn visit_str<E>(self, v: &str) -> Result<Key, E> {
                Ok(match v {
                    "type" => Key::Type,
                    "value" => Key::Value,
                    "base64" => Key::Base64,
                    _ => Key::Other,
                })
            }
        }
        d.deserialize_identifier(V)
    }
}

/// Decodes one `{"type": ..., "value": ...}` object into a column builder.
struct CellSeed<'a> {
    col: &'a mut ColumnBuilder,
    scratch: &'a mut Vec<u8>,
}

impl<'de> DeserializeSeed<'de> for CellSeed<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for CellSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Hrana value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut ty = Ty::Unknown;
        let mut val = Scalar::Absent;
        while let Some(k) = map.next_key::<Key>()? {
            match k {
                Key::Type => ty = map.next_value()?,
                Key::Value | Key::Base64 => val = map.next_value()?,
                Key::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        push_cell(self.col, self.scratch, ty, val).map_err(de::Error::custom)
    }
}

fn push_cell(col: &mut ColumnBuilder, scratch: &mut Vec<u8>, ty: Ty, val: Scalar<'_>) -> Result<(), String> {
    match (ty, val) {
        (Ty::Null, _) | (_, Scalar::Null) | (_, Scalar::Absent) => col.push_null(),
        (Ty::Integer, Scalar::Str(s)) => match s.parse::<i64>() {
            Ok(i) => col.push_i64(i),
            Err(_) => col.push_str(&s),
        },
        (Ty::Float, Scalar::Str(s)) => match s.parse::<f64>() {
            Ok(f) => col.push_f64(f),
            Err(_) => col.push_str(&s),
        },
        (Ty::Float, Scalar::I64(i)) => col.push_f64(i as f64),
        (Ty::Float, Scalar::U64(u)) => col.push_f64(u as f64),
        (Ty::Blob, Scalar::Str(s)) => {
            scratch.clear();
            B64.decode_vec(s.as_bytes(), scratch).map_err(|e| format!("bad blob in result: {e}"))?;
            col.push_bytes(scratch);
        }
        (_, Scalar::Str(s)) => col.push_str(&s),
        (_, Scalar::I64(i)) => col.push_i64(i),
        (_, Scalar::U64(u)) => col.push_u64(u),
        (_, Scalar::F64(f)) => col.push_f64(f),
        (_, Scalar::Bool(b)) => col.push_bool(b),
    }
    Ok(())
}

/// Decodes one row (a JSON array of values) into the writer's columns.
struct RowSeed<'a> {
    w: &'a mut RowWriter,
    ncols: usize,
    scratch: &'a mut Vec<u8>,
}

impl<'de> DeserializeSeed<'de> for RowSeed<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for RowSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a row")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut i = 0;
        loop {
            if i < self.ncols {
                let seed = CellSeed { col: self.w.col(i), scratch: self.scratch };
                if seq.next_element_seed(seed)?.is_none() {
                    break;
                }
            } else if seq.next_element::<IgnoredAny>()?.is_none() {
                break;
            }
            i += 1;
        }
        Ok(())
    }
}

/// Where one statement's rows go: creates the result when the first row shows the value types, streams the
/// rest, and remembers whether reading stopped early.
pub struct ResultSink<'c> {
    ctx: &'c ExecContext,
    cols: Vec<Col>,
    writer: Option<RowWriter>,
    scratch: Vec<u8>,
    /// `end_row` said stop (row limit or cancel).
    pub stopped: bool,
    /// Rows arrived after reading stopped.
    pub more: bool,
}

impl<'c> ResultSink<'c> {
    pub fn new(ctx: &'c ExecContext, cols: Vec<Col>) -> Self {
        ResultSink { ctx, cols, writer: None, scratch: Vec::new(), stopped: false, more: false }
    }

    pub fn has_columns(&self) -> bool {
        !self.cols.is_empty()
    }

    /// Reads one row from `d`.
    pub fn row<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        if self.stopped {
            self.more = true;
            return IgnoredAny::deserialize(d).map(|_| ());
        }
        let keep_going = match &mut self.writer {
            Some(w) => {
                let ncols = self.cols.len();
                RowSeed { w, ncols, scratch: &mut self.scratch }.deserialize(d)?;
                w.end_row()
            }
            None => {
                // First row: its value types settle the kind of columns without a declared type.
                let values: Vec<HValue> = Deserialize::deserialize(d)?;
                let values: Vec<Value> = values.into_iter().map(HValue::into_value).collect();
                let meta = column_meta(&self.cols, Some(&values));
                let mut w = self.ctx.rows(meta);
                for (i, v) in values.into_iter().enumerate().take(self.cols.len()) {
                    w.col(i).push_value(v);
                }
                let ok = w.end_row();
                self.writer = Some(w);
                ok
            }
        };
        if !keep_going {
            self.stopped = true;
        }
        Ok(())
    }

    /// Publishes the result: rows (possibly none) when the statement has columns, `done` otherwise.
    /// `fully_read` says every row the server sent was seen (so a stop at the limit knows whether more rows
    /// existed).
    pub fn finish(mut self, affected: u64, elapsed: Duration, sql: &str, fully_read: bool) {
        if let Some(w) = self.writer.take() {
            w.finish(self.more || (self.stopped && !fully_read && !self.ctx.is_cancelled()));
        } else if self.has_columns() {
            let w = self.ctx.rows(column_meta(&self.cols, None));
            w.finish(false);
        } else {
            let affected = if affected > 0 || is_dml(sql) { Some(affected) } else { None };
            self.ctx.done(affected, None, elapsed);
        }
    }
}

/// Reads every row of a pipeline `rows` array into the sink.
pub fn rows_into_sink(rows: &RawValue, sink: &mut ResultSink<'_>) -> serde_json::Result<()> {
    struct All<'s, 'c>(&'s mut ResultSink<'c>);
    impl<'de> DeserializeSeed<'de> for All<'_, '_> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_seq(self)
        }
    }
    impl<'de> Visitor<'de> for All<'_, '_> {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("rows")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element_seed(One(&mut *self.0))?.is_some() {}
            Ok(())
        }
    }
    struct One<'s, 'c>(&'s mut ResultSink<'c>);
    impl<'de> DeserializeSeed<'de> for One<'_, '_> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            self.0.row(d)
        }
    }
    let mut de = serde_json::Deserializer::from_str(rows.get());
    All(sink).deserialize(&mut de)?;
    de.end()
}

/// Column metadata from declared types, or from the first row's values where nothing is declared.
pub fn column_meta(cols: &[Col], first: Option<&[Value]>) -> Vec<ColumnMeta> {
    cols.iter()
        .enumerate()
        .map(|(i, c)| {
            let name = c.name.clone().unwrap_or_else(|| format!("column{}", i + 1));
            let decl = c.decltype.clone().unwrap_or_default();
            let kind = kind_for_decltype(&decl).unwrap_or_else(|| match first.and_then(|r| r.get(i)) {
                Some(Value::Float(_)) => ValueKind::Float,
                Some(Value::Text(_)) => ValueKind::Text,
                Some(Value::Bytes(_)) => ValueKind::Binary,
                // Integers and NULL: `Int` starts with automatic storage, which settles on the first value.
                _ => ValueKind::Int,
            });
            let mut m = ColumnMeta::new(name, decl, kind);
            m.hidden = m.name.starts_with("__sag_");
            m
        })
        .collect()
}

/// The value kind for an SQLite declared type, following SQLite's affinity rules. `None` when the type says
/// little about the values (no type, or NUMERIC affinity that holds integers or reals).
pub fn kind_for_decltype(decl: &str) -> Option<ValueKind> {
    let t = decl.trim().to_ascii_uppercase();
    if t.is_empty() {
        return None;
    }
    let named = ValueKind::from_type_name(decl);
    if t.contains("INT") {
        return Some(ValueKind::Int);
    }
    if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
        return Some(match named {
            ValueKind::Json | ValueKind::Uuid | ValueKind::Date | ValueKind::Time | ValueKind::Timestamp => named,
            _ => ValueKind::Text,
        });
    }
    if t.contains("BLOB") {
        return Some(ValueKind::Binary);
    }
    if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
        return Some(ValueKind::Float);
    }
    // NUMERIC affinity: dates are usually stored as text, booleans and decimals as numbers.
    match named {
        ValueKind::Json | ValueKind::Uuid | ValueKind::Date | ValueKind::Time | ValueKind::Timestamp => Some(named),
        _ => None,
    }
}

/// Statements whose row count means something.
pub fn is_dml(sql: &str) -> bool {
    matches!(first_keyword(sql).as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "UPSERT")
}

/// The first keyword of a statement, upper-cased, skipping comments and whitespace.
pub fn first_keyword(sql: &str) -> String {
    keywords(sql, 1).into_iter().next().unwrap_or_default()
}

/// The first `n` words of a statement (outside comments), upper-cased.
pub fn keywords(sql: &str, n: usize) -> Vec<String> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() && out.len() < n {
        let c = b[i];
        if c.is_ascii_whitespace() || c == b'(' || c == b';' {
            i += 1;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(sql[s..i].to_ascii_uppercase());
        } else {
            break;
        }
    }
    out
}

/// The statement closes a transaction (COMMIT, END, ROLLBACK, or RELEASE of a savepoint).
pub fn ends_transaction(sql: &str) -> bool {
    let kw = keywords(sql, 2);
    match kw.first().map(String::as_str) {
        Some("COMMIT") | Some("END") | Some("RELEASE") => true,
        Some("ROLLBACK") => kw.get(1).map(String::as_str) != Some("TO"),
        _ => false,
    }
}

/// Whether a statement may write. Used to refuse writes on read-only connections; deliberately strict
/// (anything not known to be read-only counts as a write).
pub fn is_write(sql: &str) -> bool {
    let kw = first_keyword(sql);
    match kw.as_str() {
        "SELECT" | "VALUES" | "EXPLAIN" => false,
        // `PRAGMA x` reads; `PRAGMA x = y` / `PRAGMA x(y)` may change state.
        "PRAGMA" => {
            let s = strip_comments_and_strings(sql);
            s.contains('=') || s.contains('(')
        }
        "WITH" => {
            let s = strip_comments_and_strings(sql).to_ascii_uppercase();
            s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|w| matches!(w, "INSERT" | "UPDATE" | "DELETE" | "REPLACE"))
        }
        // BEGIN/COMMIT/ROLLBACK/SAVEPOINT/RELEASE do not write by themselves.
        "BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => false,
        _ => true,
    }
}

/// `sql` with comments and string literals blanked out, for keyword scans.
fn strip_comments_and_strings(sql: &str) -> String {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
            out.push(' ');
        } else if c == b'\'' || c == b'"' || c == b'`' || c == b'[' {
            let close = if c == b'[' { b']' } else { c };
            i += 1;
            while i < b.len() {
                if b[i] == close {
                    if b.get(i + 1) == Some(&close) && close != b']' {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            out.push_str(" x ");
        } else {
            // Push whole UTF-8 characters.
            let ch = sql[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------
// Cursor responses (newline-delimited JSON)
// ---------------------------------------------------------------------------------------------------------

/// A cursor entry other than a row, or the header line.
#[derive(Debug, Deserialize)]
pub struct CursorEntry {
    #[serde(rename = "type", default)]
    pub ty: Option<String>,
    #[serde(default)]
    pub step: Option<u32>,
    #[serde(default)]
    pub cols: Option<Vec<Col>>,
    #[serde(default)]
    pub affected_row_count: Option<u64>,
    #[serde(default)]
    pub error: Option<HranaError>,
    #[serde(default)]
    pub baton: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
}

/// The prefix sqld writes before a row's values; rows take the fast path that skips the entry object.
const ROW_PREFIX: &[u8] = br#"{"type":"row","row":"#;

/// What a cursor response said about the statement (step 0) and the transaction probe (step 1).
pub struct CursorState<'c> {
    ctx: &'c ExecContext,
    header_seen: bool,
    pub baton: Option<String>,
    pub base_url: Option<String>,
    current_step: Option<u32>,
    pub sink: Option<ResultSink<'c>>,
    pub affected: u64,
    pub error: Option<HranaError>,
    /// The `is_autocommit` probe step ran: the stream is outside a transaction.
    pub autocommit: bool,
}

impl<'c> CursorState<'c> {
    pub fn new(ctx: &'c ExecContext) -> Self {
        CursorState {
            ctx,
            header_seen: false,
            baton: None,
            base_url: None,
            current_step: None,
            sink: None,
            affected: 0,
            error: None,
            autocommit: false,
        }
    }

    /// Reading may stop: the row limit was reached or the run was cancelled.
    pub fn stopped(&self) -> bool {
        self.sink.as_ref().is_some_and(|s| s.stopped)
    }

    /// Handles one line of the response.
    pub fn line(&mut self, line: &[u8]) -> anyhow::Result<()> {
        let line = trim_ascii(line);
        if line.is_empty() {
            return Ok(());
        }
        if !self.header_seen {
            self.header_seen = true;
            let h: CursorEntry = serde_json::from_slice(line)?;
            self.baton = h.baton;
            self.base_url = h.base_url;
            return Ok(());
        }
        if line.starts_with(ROW_PREFIX) && line.ends_with(b"}") {
            if self.current_step == Some(0)
                && let Some(sink) = &mut self.sink
            {
                let inner = &line[ROW_PREFIX.len()..line.len() - 1];
                let mut de = serde_json::Deserializer::from_slice(inner);
                sink.row(&mut de)?;
                de.end()?;
            }
            return Ok(());
        }
        let e: CursorEntry = serde_json::from_slice(line)?;
        match e.ty.as_deref() {
            Some("step_begin") => {
                let step = e.step.unwrap_or(0);
                self.current_step = Some(step);
                match step {
                    0 => self.sink = Some(ResultSink::new(self.ctx, e.cols.unwrap_or_default())),
                    1 => self.autocommit = true,
                    _ => {}
                }
            }
            Some("row") => {
                // A row the fast path did not recognise (different key order or spacing).
                if self.current_step == Some(0)
                    && let Some(sink) = &mut self.sink
                {
                    #[derive(Deserialize)]
                    struct RowEntry<'a> {
                        #[serde(borrow)]
                        row: &'a RawValue,
                    }
                    let r: RowEntry<'_> = serde_json::from_slice(line)?;
                    let mut de = serde_json::Deserializer::from_str(r.row.get());
                    sink.row(&mut de)?;
                    de.end()?;
                }
            }
            Some("step_end") => {
                if self.current_step == Some(0) {
                    self.affected = e.affected_row_count.unwrap_or(0);
                }
                self.current_step = None;
            }
            Some("step_error") => {
                if e.step.unwrap_or(0) == 0 {
                    self.error = e.error;
                }
                self.current_step = None;
            }
            Some("error") => {
                let err = e.error.unwrap_or(HranaError { message: "cursor failed".into(), code: None });
                anyhow::bail!(err.to_db_error(&self.ctx.statement));
            }
            _ => {}
        }
        Ok(())
    }
}

fn trim_ascii(mut b: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = b {
        if first.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = b {
        if last.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    b
}

/// Splits a byte stream into lines across chunk boundaries.
#[derive(Default)]
pub struct LineBuffer {
    buf: Vec<u8>,
}

impl LineBuffer {
    /// Calls `f` for each complete line in `chunk` (plus what was buffered before it).
    pub fn feed(&mut self, chunk: &[u8], mut f: impl FnMut(&[u8]) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let mut start = 0;
        while let Some(p) = chunk[start..].iter().position(|&c| c == b'\n') {
            let end = start + p;
            if self.buf.is_empty() {
                f(&chunk[start..end])?;
            } else {
                self.buf.extend_from_slice(&chunk[start..end]);
                let line = std::mem::take(&mut self.buf);
                f(&line)?;
                self.buf = line;
                self.buf.clear();
            }
            start = end + 1;
        }
        self.buf.extend_from_slice(&chunk[start..]);
        Ok(())
    }

    /// The last line, when the stream did not end with a newline.
    pub fn finish(&mut self, mut f: impl FnMut(&[u8]) -> anyhow::Result<()>) -> anyhow::Result<()> {
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            f(&line)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    V3,
    V2,
}

impl Proto {
    pub fn pipeline_path(self) -> &'static str {
        match self {
            Proto::V3 => "/v3/pipeline",
            Proto::V2 => "/v2/pipeline",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Proto::V3 => "Hrana 3 over HTTP",
            Proto::V2 => "Hrana 2 over HTTP",
        }
    }
}

/// An HTTP failure, with the Hrana error the body carried when it had one.
#[derive(Debug, Clone)]
pub struct HttpFailure {
    pub status: u16,
    pub error: HranaError,
}

impl HttpFailure {
    /// The stream named by the baton is gone (expired or never existed).
    pub fn is_stream_gone(&self) -> bool {
        matches!(self.error.code.as_deref(), Some("STREAM_EXPIRED") | Some("STREAM_CLOSED"))
            || self.error.message.contains("invalid baton")
            || self.error.message.contains("stream has expired")
    }

    pub fn into_error(self, sql: &str) -> anyhow::Error {
        if self.status == 401 || self.status == 403 {
            let mut e = DbError::new(format!(
                "Turso refused the request (HTTP {}): {}. Check the auth token.",
                self.status, self.error.message
            ));
            e.code = self.error.code;
            return e.into();
        }
        self.error.to_db_error(sql).into()
    }
}

/// Reads an error body: `{"message", "code"}`, `{"error": "..."}` or plain text.
pub fn parse_error_body(status: u16, body: &[u8]) -> HttpFailure {
    #[derive(Deserialize)]
    struct Body {
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        error: Option<serde_json::Value>,
    }
    let text = String::from_utf8_lossy(body).trim().to_string();
    let error = match serde_json::from_slice::<Body>(body) {
        Ok(b) => {
            let msg = b
                .message
                .or_else(|| match b.error {
                    Some(serde_json::Value::String(s)) => Some(s),
                    Some(serde_json::Value::Object(o)) => o.get("message").and_then(|m| m.as_str()).map(str::to_string),
                    _ => None,
                })
                .unwrap_or_else(|| text.clone());
            HranaError { message: strip_internal(&msg), code: b.code }
        }
        Err(_) => HranaError { message: if text.is_empty() { format!("HTTP {status}") } else { text }, code: None },
    };
    HttpFailure { status, error }
}

/// sqld wraps some errors as ``Internal Error: `...` ``.
fn strip_internal(m: &str) -> String {
    m.strip_prefix("Internal Error: `").and_then(|s| s.strip_suffix('`')).unwrap_or(m).to_string()
}

pub struct Client {
    http: reqwest::Client,
    /// `https://host[:port][/path]`, no trailing slash.
    pub base: String,
    token: Option<String>,
}

impl Client {
    pub fn new(base: String, token: Option<String>) -> anyhow::Result<Arc<Self>> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_nodelay(true)
            .user_agent(concat!("Sagittarion/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Arc::new(Client { http, base, token }))
    }

    fn url(&self, base_url: Option<&str>, path: &str) -> String {
        let base = base_url.map(|b| b.trim_end_matches('/')).unwrap_or(&self.base);
        format!("{base}{path}")
    }

    /// POSTs a JSON body; returns the response when the status is 2xx.
    pub async fn post(
        &self,
        base_url: Option<&str>,
        path: &str,
        body: Vec<u8>,
    ) -> anyhow::Result<Result<reqwest::Response, HttpFailure>> {
        let mut req = self.http.post(self.url(base_url, path)).header("content-type", "application/json").body(body);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.map_err(|e| anyhow::anyhow!("Turso request failed: {e}"))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(Ok(resp));
        }
        let body = resp.bytes().await.unwrap_or_default();
        Ok(Err(parse_error_body(status.as_u16(), &body)))
    }

    /// Runs a pipeline and returns the response body.
    pub async fn pipeline(
        &self,
        proto: Proto,
        base_url: Option<&str>,
        req: &PipelineRequest<'_>,
    ) -> anyhow::Result<Result<Bytes, HttpFailure>> {
        let body = serde_json::to_vec(req)?;
        match self.post(base_url, proto.pipeline_path(), body).await? {
            Ok(resp) => Ok(Ok(resp.bytes().await.map_err(|e| anyhow::anyhow!("Turso response failed: {e}"))?)),
            Err(f) => Ok(Err(f)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag_core::{Cell, Outcome, Run};

    fn ctx() -> (Arc<Run>, ExecContext) {
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run.clone(), "select");
        (run, ctx)
    }

    fn rows_of(run: &Run) -> Vec<Vec<Value>> {
        for o in run.outcomes() {
            if let Outcome::Rows(rs) = o {
                let snap = rs.snapshot();
                return (0..snap.rows).map(|r| snap.row_values(r)).collect();
            }
        }
        panic!("no rows")
    }

    #[test]
    fn decodes_cursor_stream_across_chunks() {
        let body = concat!(
            r#"{"baton":"b1","base_url":null}"#,
            "\n",
            r#"{"type":"step_begin","step":0,"cols":[{"name":"a","decltype":"INTEGER"},{"name":"b","decltype":null},{"name":"c","decltype":null},{"name":"d","decltype":null},{"name":"__sag_rowid","decltype":null}]}"#,
            "\n",
            r#"{"type":"row","row":[{"type":"integer","value":"1"},{"type":"float","value":2.5},{"type":"text","value":"x\"y"},{"type":"blob","base64":"AQI"},{"type":"integer","value":"7"}]}"#,
            "\n",
            r#"{"type":"row","row":[{"type":"null"},{"type":"float","value":3},{"type":"text","value":"héllo"},{"type":"null"},{"type":"integer","value":"8"}]}"#,
            "\n",
            r#"{"row":[{"value":"9223372036854775807","type":"integer"},{"type":"float","value":null},{"type":"text","value":""},{"type":"blob","base64":"AQI="},{"type":"integer","value":"9"}],"type":"row"}"#,
            "\n",
            r#"{"type":"step_end","affected_row_count":0,"last_insert_rowid":null}"#,
            "\n",
            r#"{"type":"step_begin","step":1,"cols":[{"name":"1","decltype":null}]}"#,
            "\n",
            r#"{"type":"row","row":[{"type":"integer","value":"1"}]}"#,
            "\n",
            r#"{"type":"step_end","affected_row_count":0,"last_insert_rowid":null}"#,
            "\n",
            r#"{"type":"replication_index","replication_index":null}"#
        );
        // Every chunking of the body must decode the same.
        for chunk in [1usize, 3, 7, 64, 4096] {
            let (run, ctx) = ctx();
            let mut st = CursorState::new(&ctx);
            let mut lines = LineBuffer::default();
            for c in body.as_bytes().chunks(chunk) {
                lines.feed(c, |l| st.line(l)).unwrap();
            }
            lines.finish(|l| st.line(l)).unwrap();
            assert_eq!(st.baton.as_deref(), Some("b1"));
            assert!(st.autocommit);
            assert!(st.error.is_none());
            st.sink.take().unwrap().finish(0, Duration::ZERO, "select", true);
            let rows = rows_of(&run);
            assert_eq!(rows.len(), 3);
            assert_eq!(
                rows[0],
                vec![
                    Value::Int(1),
                    Value::Float(2.5),
                    Value::Text("x\"y".into()),
                    Value::Bytes(vec![1, 2]),
                    Value::Int(7)
                ]
            );
            assert_eq!(rows[1][0], Value::Null);
            assert_eq!(rows[1][1], Value::Float(3.0));
            assert_eq!(rows[1][2], Value::Text("héllo".into()));
            assert_eq!(rows[2][0], Value::Int(i64::MAX));
            assert_eq!(rows[2][1], Value::Null);
            assert_eq!(rows[2][3], Value::Bytes(vec![1, 2]));
            let Outcome::Rows(rs) = &run.outcomes()[0] else { panic!() };
            assert_eq!(rs.columns[0].kind, ValueKind::Int);
            assert_eq!(rs.columns[1].kind, ValueKind::Float);
            assert_eq!(rs.columns[2].kind, ValueKind::Text);
            assert_eq!(rs.columns[3].kind, ValueKind::Binary);
            assert!(rs.columns[4].hidden);
            assert!(!rs.columns[0].hidden);
        }
    }

    #[test]
    fn cursor_reports_step_errors_and_transactions() {
        let body = concat!(
            r#"{"baton":"b2","base_url":"https://other"}"#,
            "\n",
            r#"{"type":"step_error","step":0,"error":{"message":"SQLite error: no such table: nope","code":"SQLITE_UNKNOWN"}}"#,
            "\n",
            r#"{"type":"replication_index","replication_index":null}"#,
            "\n"
        );
        let (_run, ctx) = ctx();
        let mut st = CursorState::new(&ctx);
        let mut lines = LineBuffer::default();
        lines.feed(body.as_bytes(), |l| st.line(l)).unwrap();
        lines.finish(|l| st.line(l)).unwrap();
        // The probe step did not run: a transaction is open.
        assert!(!st.autocommit);
        assert_eq!(st.base_url.as_deref(), Some("https://other"));
        let e = st.error.unwrap().to_db_error("select * from nope");
        assert_eq!(e.message, "no such table: nope");
        assert_eq!(e.code.as_deref(), Some("SQLITE_UNKNOWN"));
    }

    #[test]
    fn row_limit_stops_writing() {
        let run = Arc::new(Run::default());
        let mut ctx = ExecContext::new(run.clone(), "select");
        ctx.max_rows = Some(2);
        let mut st = CursorState::new(&ctx);
        st.line(br#"{"baton":null,"base_url":null}"#).unwrap();
        st.line(br#"{"type":"step_begin","step":0,"cols":[{"name":"a","decltype":"INTEGER"}]}"#).unwrap();
        for i in 0..5 {
            assert_eq!(st.stopped(), i >= 2);
            st.line(format!(r#"{{"type":"row","row":[{{"type":"integer","value":"{i}"}}]}}"#).as_bytes()).unwrap();
        }
        let sink = st.sink.take().unwrap();
        assert!(sink.more);
        sink.finish(0, Duration::ZERO, "select", true);
        let Outcome::Rows(rs) = &run.outcomes()[0] else { panic!() };
        assert_eq!(rs.row_count(), 2);
        assert!(rs.status().truncated);
        assert_eq!(rs.snapshot().cell(1, 0), Cell::Int(1));
    }

    #[test]
    fn pipeline_rows_decode() {
        let body = r#"{"baton":null,"base_url":null,"results":[{"type":"ok","response":{"type":"execute","result":{"cols":[{"name":"n","decltype":null},{"name":"t","decltype":"TEXT"}],"rows":[[{"type":"integer","value":"5"},{"type":"text","value":"a"}],[{"type":"integer","value":"6"},{"type":"null"}]],"affected_row_count":0,"last_insert_rowid":null}}},{"type":"error","error":{"message":"SQL string could not be parsed: syntax error around L1:6: `selec`","code":"SQL_PARSE_ERROR"}}]}"#;
        let resp: PipelineResponse<'_> = serde_json::from_str(body).unwrap();
        let mut results = resp.results.into_iter();
        let r = results.next().unwrap().into_response().unwrap();
        let res: StmtResult<'_> = serde_json::from_str(r.result.unwrap().get()).unwrap();
        let owned = owned_rows(res.rows).unwrap();
        assert_eq!(owned, vec![vec![Value::Int(5), Value::Text("a".into())], vec![Value::Int(6), Value::Null]]);
        let (run, ctx) = ctx();
        let mut sink = ResultSink::new(&ctx, res.cols.clone());
        rows_into_sink(res.rows, &mut sink).unwrap();
        sink.finish(0, Duration::ZERO, "select", true);
        assert_eq!(rows_of(&run), owned);
        let err = results.next().unwrap().into_response().unwrap_err();
        let e = err.to_db_error("selec 1");
        assert_eq!(e.position, Some(6));
        assert_eq!(e.code.as_deref(), Some("SQL_PARSE_ERROR"));
    }

    #[test]
    fn statement_without_columns_reports_done() {
        let (run, ctx) = ctx();
        let sink = ResultSink::new(&ctx, vec![]);
        sink.finish(3, Duration::ZERO, "update t set a = 1", true);
        match &run.outcomes()[0] {
            Outcome::Done { affected, .. } => assert_eq!(*affected, Some(3)),
            _ => panic!(),
        }
        let (run, ctx) = self::ctx();
        ResultSink::new(&ctx, vec![]).finish(0, Duration::ZERO, "create table t(a)", true);
        match &run.outcomes()[0] {
            Outcome::Done { affected, .. } => assert_eq!(*affected, None),
            _ => panic!(),
        }
    }

    #[test]
    fn error_bodies() {
        let f =
            parse_error_body(400, br#"{"message":"The stream has expired due to inactivity","code":"STREAM_EXPIRED"}"#);
        assert!(f.is_stream_gone());
        let f = parse_error_body(400, b"Received an invalid baton");
        assert!(f.is_stream_gone());
        let f = parse_error_body(
            500,
            br#"{"error":"Internal Error: `SQL string could not be parsed: syntax error around L2:3: `x``"}"#,
        );
        assert!(!f.is_stream_gone());
        assert!(f.error.message.starts_with("SQL string could not be parsed"));
        let e = f.error.to_db_error("select 1,\n  x y");
        assert_eq!(e.position, Some(13));
        let e = HranaError { message: "SQL input error: no such column: frm (at offset 12)".into(), code: None }
            .to_db_error("SELECT 1,\n  frm x");
        assert_eq!(e.message, "no such column: frm");
        assert_eq!(e.position, Some(13));
        let e = HranaError { message: "SQL input error: no such column: x (at offset 15)".into(), code: None }
            .to_db_error("SELECT 'éé', x");
        assert_eq!(e.position, Some(14));
    }

    #[test]
    fn decltype_kinds() {
        assert_eq!(kind_for_decltype("INTEGER"), Some(ValueKind::Int));
        assert_eq!(kind_for_decltype("BIGINT"), Some(ValueKind::Int));
        assert_eq!(kind_for_decltype("varchar(20)"), Some(ValueKind::Text));
        assert_eq!(kind_for_decltype("TEXT"), Some(ValueKind::Text));
        assert_eq!(kind_for_decltype("BLOB"), Some(ValueKind::Binary));
        assert_eq!(kind_for_decltype("DOUBLE PRECISION"), Some(ValueKind::Float));
        assert_eq!(kind_for_decltype("DATETIME"), Some(ValueKind::Timestamp));
        assert_eq!(kind_for_decltype("BOOLEAN"), None);
        assert_eq!(kind_for_decltype("NUMERIC(10,2)"), None);
        assert_eq!(kind_for_decltype(""), None);
    }

    #[test]
    fn classifies_writes() {
        assert!(!is_write("select * from t"));
        assert!(!is_write("  -- hi\n /* x */ SELECT 1"));
        assert!(!is_write("with x as (select 1) select * from x"));
        assert!(is_write("with x as (select 1) insert into t select * from x"));
        assert!(!is_write("with x as (select 'insert') select * from x"));
        assert!(!is_write("pragma table_info"));
        assert!(is_write("pragma journal_mode = wal"));
        assert!(is_write("insert into t values (1)"));
        assert!(is_write("create table t(a)"));
        assert!(is_write("drop table t"));
        assert!(!is_write("explain query plan delete from t"));
        assert!(is_dml("  UPDATE t SET a = 1"));
        assert_eq!(keywords("rollback to x", 2), vec!["ROLLBACK", "TO"]);
    }
}
