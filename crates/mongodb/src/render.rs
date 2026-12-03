//! BSON documents → columnar rows, and BSON → relaxed Extended JSON text.
//!
//! Columns are the top-level fields of a sample of the result (`_id` first). When the sample did not
//! reach the end of the cursor, a trailing `$other` column holds, as JSON, any field a later document has
//! that the sample did not show.

use std::collections::HashMap;
use std::fmt::Write as _;

use mongodb::bson::spec::BinarySubtype;
use mongodb::bson::{Bson, RawBsonRef, RawDocument};
use sag_core::{ColumnBuilder, ColumnMeta, RowWriter, ValueKind};

use crate::parse::format_iso_date;

/// The trailing column for fields the sample did not show.
pub const OTHER: &str = "$other";

// Type bits seen per field.
pub const T_INT32: u16 = 1;
pub const T_INT64: u16 = 1 << 1;
pub const T_DOUBLE: u16 = 1 << 2;
pub const T_BOOL: u16 = 1 << 3;
pub const T_STRING: u16 = 1 << 4;
pub const T_OID: u16 = 1 << 5;
pub const T_DATE: u16 = 1 << 6;
pub const T_DEC: u16 = 1 << 7;
pub const T_DOC: u16 = 1 << 8;
pub const T_ARR: u16 = 1 << 9;
pub const T_BIN: u16 = 1 << 10;
pub const T_UUID: u16 = 1 << 11;
pub const T_NULL: u16 = 1 << 12;
pub const T_OTHER: u16 = 1 << 13;

pub fn type_bit(v: &RawBsonRef<'_>) -> u16 {
    match v {
        RawBsonRef::Int32(_) => T_INT32,
        RawBsonRef::Int64(_) => T_INT64,
        RawBsonRef::Double(_) => T_DOUBLE,
        RawBsonRef::Boolean(_) => T_BOOL,
        RawBsonRef::String(_) => T_STRING,
        RawBsonRef::ObjectId(_) => T_OID,
        RawBsonRef::DateTime(_) => T_DATE,
        RawBsonRef::Decimal128(_) => T_DEC,
        RawBsonRef::Document(_) => T_DOC,
        RawBsonRef::Array(_) => T_ARR,
        RawBsonRef::Binary(b) if is_uuid(b.subtype, b.bytes) => T_UUID,
        RawBsonRef::Binary(_) => T_BIN,
        RawBsonRef::Null | RawBsonRef::Undefined => T_NULL,
        _ => T_OTHER,
    }
}

fn is_uuid(sub: BinarySubtype, bytes: &[u8]) -> bool {
    sub == BinarySubtype::Uuid && bytes.len() == 16
}

/// The grid kind and the BSON type name shown for a field with these type bits.
pub fn kind_of(bits: u16) -> (ValueKind, &'static str) {
    let b = bits & !T_NULL;
    let only = |mask: u16| b != 0 && b & !mask == 0;
    if b == 0 {
        (ValueKind::Text, "null")
    } else if b == T_INT32 {
        (ValueKind::Int, "int")
    } else if only(T_INT32 | T_INT64) {
        (ValueKind::Int, "long")
    } else if only(T_INT32 | T_INT64 | T_DOUBLE) {
        (ValueKind::Float, "double")
    } else if b == T_BOOL {
        (ValueKind::Bool, "bool")
    } else if b == T_STRING {
        (ValueKind::Text, "string")
    } else if b == T_OID {
        (ValueKind::Text, "objectId")
    } else if b == T_DATE {
        (ValueKind::Timestamp, "date")
    } else if only(T_DEC | T_INT32 | T_INT64 | T_DOUBLE) {
        (ValueKind::Decimal, "decimal")
    } else if b == T_DOC {
        (ValueKind::Json, "object")
    } else if b == T_ARR {
        (ValueKind::Json, "array")
    } else if only(T_DOC | T_ARR) {
        (ValueKind::Json, "object/array")
    } else if b == T_BIN {
        (ValueKind::Binary, "binData")
    } else if b == T_UUID {
        (ValueKind::Uuid, "uuid")
    } else {
        (ValueKind::Text, "mixed")
    }
}

/// The type names of the bits, for table details (`string | null`).
pub fn type_names(bits: u16) -> String {
    const NAMES: [(u16, &str); 14] = [
        (T_INT32, "int"),
        (T_INT64, "long"),
        (T_DOUBLE, "double"),
        (T_DEC, "decimal"),
        (T_BOOL, "bool"),
        (T_STRING, "string"),
        (T_OID, "objectId"),
        (T_DATE, "date"),
        (T_DOC, "object"),
        (T_ARR, "array"),
        (T_BIN, "binData"),
        (T_UUID, "uuid"),
        (T_OTHER, "other"),
        (T_NULL, "null"),
    ];
    let names: Vec<&str> = NAMES.iter().filter(|(b, _)| bits & b != 0).map(|(_, n)| *n).collect();
    if names.is_empty() { "null".into() } else { names.join(" | ") }
}

/// How values are pushed into a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Int,
    Float,
    Bool,
    Binary,
    /// Text storage: scalars in their plain text form, documents as JSON.
    Text,
    /// Text storage, everything as relaxed Extended JSON.
    Json,
}

fn mode_of(kind: ValueKind) -> Mode {
    match kind {
        ValueKind::Int => Mode::Int,
        ValueKind::Float => Mode::Float,
        ValueKind::Bool => Mode::Bool,
        ValueKind::Binary => Mode::Binary,
        ValueKind::Json => Mode::Json,
        _ => Mode::Text,
    }
}

/// Collects top-level field names and types from sampled documents.
#[derive(Default)]
pub struct Sampler {
    names: Vec<String>,
    bits: Vec<u16>,
    present: Vec<u32>,
    index: HashMap<String, usize>,
    docs: u32,
}

impl Sampler {
    pub fn add(&mut self, doc: &RawDocument) {
        self.docs += 1;
        for el in doc.iter() {
            let Ok((k, v)) = el else { break };
            let i = match self.index.get(k) {
                Some(i) => *i,
                None => {
                    self.index.insert(k.to_string(), self.names.len());
                    self.names.push(k.to_string());
                    self.bits.push(0);
                    self.present.push(0);
                    self.names.len() - 1
                }
            };
            self.bits[i] |= type_bit(&v);
            self.present[i] += 1;
        }
    }

    pub fn docs(&self) -> u32 {
        self.docs
    }

    /// `(name, type bits, documents having the field)` in first-seen order, `_id` first.
    pub fn fields(&self) -> Vec<(String, u16, u32)> {
        let mut out: Vec<(String, u16, u32)> =
            (0..self.names.len()).map(|i| (self.names[i].clone(), self.bits[i], self.present[i])).collect();
        if let Some(p) = out.iter().position(|(n, _, _)| n == "_id") {
            let id = out.remove(p);
            out.insert(0, id);
        }
        out
    }

    /// The result columns. `complete`: the sample is the whole result, so no `$other` column is needed.
    pub fn shape(&self, complete: bool) -> Shape {
        let fields = self.fields();
        let mut cols: Vec<(String, ValueKind, &'static str)> = fields
            .into_iter()
            .map(|(n, b, _)| {
                let (k, t) = kind_of(b);
                (n, k, t)
            })
            .collect();
        if cols.is_empty() && complete {
            // No documents: still show the usual key column.
            cols.push(("_id".into(), ValueKind::Text, "objectId"));
        }
        Shape::new(cols, !complete)
    }
}

/// Result columns and how each is written.
pub struct Shape {
    pub columns: Vec<ColumnMeta>,
    modes: Vec<Mode>,
    index: HashMap<String, usize>,
    other: Option<usize>,
}

impl Shape {
    pub fn new(cols: Vec<(String, ValueKind, &'static str)>, with_other: bool) -> Shape {
        let mut columns = Vec::with_capacity(cols.len() + 1);
        let mut modes = Vec::with_capacity(cols.len() + 1);
        let mut index = HashMap::with_capacity(cols.len());
        for (name, kind, ty) in cols {
            index.insert(name.clone(), columns.len());
            modes.push(mode_of(kind));
            let mut meta = ColumnMeta::new(name, ty, kind);
            meta.nullable = Some(true);
            columns.push(meta);
        }
        let other = with_other.then(|| {
            columns.push(ColumnMeta::new(OTHER, "object", ValueKind::Json));
            modes.push(Mode::Json);
            columns.len() - 1
        });
        Shape { columns, modes, index, other }
    }

    /// One `value` column with a kind inferred from `bits`.
    pub fn single(name: &str, bits: u16) -> Shape {
        let (k, t) = kind_of(bits);
        Shape::new(vec![(name.to_string(), k, t)], false)
    }

    pub fn key_index(&self, name: &str) -> Option<usize> {
        self.index.get(name).copied()
    }
}

/// Writes documents as rows.
pub struct DocWriter {
    shape: Shape,
    stamp: Vec<u32>,
    row: u32,
    scratch: String,
    other: String,
}

impl DocWriter {
    pub fn new(shape: Shape) -> Self {
        let n = shape.columns.len();
        DocWriter { shape, stamp: vec![0; n], row: 0, scratch: String::new(), other: String::new() }
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    /// Writes one document as a row; returns [`RowWriter::end_row`]'s answer.
    #[inline]
    pub fn write(&mut self, w: &mut RowWriter, doc: &RawDocument) -> bool {
        self.row = self.row.wrapping_add(1);
        if self.row == 0 {
            self.stamp.fill(0);
            self.row = 1;
        }
        let n = self.shape.columns.len();
        let mut expect = 0usize;
        self.other.clear();
        for el in doc.iter() {
            let Ok((k, v)) = el else { break };
            let ci = if expect < n && self.shape.columns[expect].name == k {
                Some(expect)
            } else {
                self.shape.index.get(k).copied()
            };
            match ci {
                Some(ci) if self.stamp[ci] != self.row => {
                    self.stamp[ci] = self.row;
                    expect = ci + 1;
                    write_value(w.col(ci), self.shape.modes[ci], v, &mut self.scratch);
                }
                _ => {
                    if self.shape.other.is_some() {
                        self.other.push_str(if self.other.is_empty() { "{" } else { ", " });
                        json_str(&mut self.other, k);
                        self.other.push_str(": ");
                        json(&mut self.other, v);
                    }
                }
            }
        }
        if let Some(oi) = self.shape.other
            && !self.other.is_empty()
        {
            self.other.push('}');
            w.col(oi).push_str(&self.other);
        }
        w.end_row()
    }

    /// Writes a single value as a row of a [`Shape::single`] result.
    pub fn write_one(&mut self, w: &mut RowWriter, v: RawBsonRef<'_>) -> bool {
        write_value(w.col(0), self.shape.modes[0], v, &mut self.scratch);
        w.end_row()
    }
}

/// Pushes one value into a column.
#[inline]
pub fn write_value(col: &mut ColumnBuilder, mode: Mode, v: RawBsonRef<'_>, scratch: &mut String) {
    let text = matches!(mode, Mode::Text | Mode::Json);
    match v {
        RawBsonRef::Null | RawBsonRef::Undefined => col.push_null(),
        RawBsonRef::Int32(i) => col.push_i64(i as i64),
        RawBsonRef::Int64(i) => col.push_i64(i),
        RawBsonRef::Double(f) if !text => col.push_f64(f),
        RawBsonRef::Boolean(b) if !text => col.push_bool(b),
        RawBsonRef::Boolean(b) => col.push_str(if b { "true" } else { "false" }),
        RawBsonRef::String(s) if mode != Mode::Json => col.push_str(s),
        RawBsonRef::ObjectId(o) if mode != Mode::Json => {
            let mut buf = [0u8; 24];
            col.push_str(oid_hex(&o.bytes(), &mut buf));
        }
        RawBsonRef::DateTime(d) if mode != Mode::Json => {
            scratch.clear();
            if !format_iso_date(d.timestamp_millis(), scratch) {
                let _ = write!(scratch, "{}", d.timestamp_millis());
            }
            col.push_str(scratch);
        }
        RawBsonRef::Decimal128(d) if mode != Mode::Json => {
            scratch.clear();
            let _ = write!(scratch, "{d}");
            col.push_str(scratch);
        }
        RawBsonRef::Binary(b) if mode == Mode::Binary => col.push_bytes(b.bytes),
        RawBsonRef::Binary(b) if mode == Mode::Text && is_uuid(b.subtype, b.bytes) => {
            let mut buf = uuid::Uuid::encode_buffer();
            let u = uuid::Uuid::from_slice(b.bytes).unwrap_or_default();
            col.push_str(u.hyphenated().encode_lower(&mut buf));
        }
        RawBsonRef::Binary(b) if mode == Mode::Text => {
            scratch.clear();
            scratch.push_str("\\x");
            push_hex(scratch, b.bytes);
            col.push_str(scratch);
        }
        RawBsonRef::Double(f) if mode == Mode::Text => {
            scratch.clear();
            plain_double(scratch, f);
            col.push_str(scratch);
        }
        other => {
            scratch.clear();
            json(scratch, other);
            col.push_str(scratch);
        }
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn push_hex(out: &mut String, b: &[u8]) {
    out.reserve(b.len() * 2);
    for &x in b {
        out.push(HEX[(x >> 4) as usize] as char);
        out.push(HEX[(x & 15) as usize] as char);
    }
}

pub fn oid_hex<'a>(bytes: &[u8; 12], buf: &'a mut [u8; 24]) -> &'a str {
    for (i, &x) in bytes.iter().enumerate() {
        buf[i * 2] = HEX[(x >> 4) as usize];
        buf[i * 2 + 1] = HEX[(x & 15) as usize];
    }
    std::str::from_utf8(buf).unwrap_or("")
}

/// A double as plain text: shortest round-trip form, `.0` on integral values.
fn plain_double(out: &mut String, f: f64) {
    if f.is_nan() {
        out.push_str("NaN");
    } else if f.is_infinite() {
        out.push_str(if f > 0.0 { "Infinity" } else { "-Infinity" });
    } else {
        // Debug is the shortest round-trip form with `.0` on integral values and exponents for extremes.
        let _ = write!(out, "{f:?}");
    }
}

/// A JSON string literal.
pub fn json_str(out: &mut String, s: &str) {
    out.push('"');
    let b = s.as_bytes();
    let mut run = 0;
    for (i, &c) in b.iter().enumerate() {
        let esc: &str = match c {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0..=0x1f | 0x7f => "",
            _ => continue,
        };
        out.push_str(&s[run..i]);
        if esc.is_empty() {
            let _ = write!(out, "\\u{:04x}", c);
        } else {
            out.push_str(esc);
        }
        run = i + 1;
    }
    out.push_str(&s[run..]);
    out.push('"');
}

/// Relaxed Extended JSON, the way mongosh's `EJSON.stringify(v, {relaxed: true})` writes it, with spaces after
/// `:` and `,`.
pub fn json(out: &mut String, v: RawBsonRef<'_>) {
    match v {
        RawBsonRef::Double(f) => {
            if f.is_finite() {
                let _ = write!(out, "{f:?}");
            } else {
                out.push_str("{\"$numberDouble\": \"");
                plain_double(out, f);
                out.push_str("\"}");
            }
        }
        RawBsonRef::String(s) => json_str(out, s),
        RawBsonRef::Document(d) => {
            out.push('{');
            let mut first = true;
            for el in d.iter() {
                let Ok((k, v)) = el else { break };
                if !first {
                    out.push_str(", ");
                }
                first = false;
                json_str(out, k);
                out.push_str(": ");
                json(out, v);
            }
            out.push('}');
        }
        RawBsonRef::Array(a) => {
            out.push('[');
            let mut first = true;
            for v in a {
                let Ok(v) = v else { break };
                if !first {
                    out.push_str(", ");
                }
                first = false;
                json(out, v);
            }
            out.push(']');
        }
        RawBsonRef::Boolean(b) => out.push_str(if b { "true" } else { "false" }),
        RawBsonRef::Null => out.push_str("null"),
        RawBsonRef::Undefined => out.push_str("{\"$undefined\": true}"),
        RawBsonRef::Int32(i) => {
            let _ = write!(out, "{i}");
        }
        RawBsonRef::Int64(i) => {
            let _ = write!(out, "{i}");
        }
        RawBsonRef::ObjectId(o) => {
            let mut buf = [0u8; 24];
            out.push_str("{\"$oid\": \"");
            out.push_str(oid_hex(&o.bytes(), &mut buf));
            out.push_str("\"}");
        }
        RawBsonRef::DateTime(d) => {
            out.push_str("{\"$date\": ");
            let ms = d.timestamp_millis();
            let before = out.len();
            out.push('"');
            if format_iso_date(ms, out) && ms >= 0 {
                out.push('"');
            } else {
                out.truncate(before);
                let _ = write!(out, "{{\"$numberLong\": \"{ms}\"}}");
            }
            out.push('}');
        }
        RawBsonRef::Decimal128(d) => {
            let _ = write!(out, "{{\"$numberDecimal\": \"{d}\"}}");
        }
        RawBsonRef::Binary(b) => {
            if is_uuid(b.subtype, b.bytes) {
                let mut buf = uuid::Uuid::encode_buffer();
                let u = uuid::Uuid::from_slice(b.bytes).unwrap_or_default();
                out.push_str("{\"$uuid\": \"");
                out.push_str(u.hyphenated().encode_lower(&mut buf));
                out.push_str("\"}");
            } else {
                use base64::Engine;
                out.push_str("{\"$binary\": {\"base64\": \"");
                base64::engine::general_purpose::STANDARD.encode_string(b.bytes, out);
                let sub: u8 = b.subtype.into();
                let _ = write!(out, "\", \"subType\": \"{sub:02x}\"}}}}");
            }
        }
        RawBsonRef::RegularExpression(r) => {
            out.push_str("{\"$regularExpression\": {\"pattern\": ");
            json_str(out, r.pattern);
            out.push_str(", \"options\": ");
            json_str(out, r.options);
            out.push_str("}}");
        }
        RawBsonRef::Timestamp(t) => {
            let _ = write!(out, "{{\"$timestamp\": {{\"t\": {}, \"i\": {}}}}}", t.time, t.increment);
        }
        RawBsonRef::JavaScriptCode(c) => {
            out.push_str("{\"$code\": ");
            json_str(out, c);
            out.push('}');
        }
        RawBsonRef::JavaScriptCodeWithScope(c) => {
            out.push_str("{\"$code\": ");
            json_str(out, c.code);
            out.push_str(", \"$scope\": ");
            json(out, RawBsonRef::Document(c.scope));
            out.push('}');
        }
        RawBsonRef::Symbol(s) => {
            out.push_str("{\"$symbol\": ");
            json_str(out, s);
            out.push('}');
        }
        RawBsonRef::MaxKey => out.push_str("{\"$maxKey\": 1}"),
        RawBsonRef::MinKey => out.push_str("{\"$minKey\": 1}"),
        other => match Bson::try_from(other) {
            Ok(b) => out.push_str(&b.into_relaxed_extjson().to_string()),
            Err(_) => out.push_str("null"),
        },
    }
}

/// Relaxed Extended JSON of an owned value.
pub fn bson_json(v: &Bson) -> String {
    let mut out = String::new();
    match v {
        Bson::Document(d) => match mongodb::bson::RawDocumentBuf::from_document(d) {
            Ok(raw) => json(&mut out, RawBsonRef::Document(&raw)),
            Err(_) => out = v.clone().into_relaxed_extjson().to_string(),
        },
        other => {
            let mut wrapper = mongodb::bson::Document::new();
            wrapper.insert("v", other.clone());
            match mongodb::bson::RawDocumentBuf::from_document(&wrapper) {
                Ok(raw) => match raw.get("v") {
                    Ok(Some(r)) => json(&mut out, r),
                    _ => out = other.clone().into_relaxed_extjson().to_string(),
                },
                Err(_) => out = other.clone().into_relaxed_extjson().to_string(),
            }
        }
    }
    out
}

/// An owned value the way mongosh prints it in messages: `ObjectId('…')`, `ISODate('…')`, else JSON.
pub fn shell_repr(v: &Bson) -> String {
    match v {
        Bson::ObjectId(o) => format!("ObjectId('{}')", o.to_hex()),
        Bson::DateTime(d) => {
            let mut s = String::new();
            if format_iso_date(d.timestamp_millis(), &mut s) {
                format!("ISODate('{s}')")
            } else {
                format!("new Date({})", d.timestamp_millis())
            }
        }
        Bson::Binary(b) if b.subtype == BinarySubtype::Uuid && b.bytes.len() == 16 => {
            format!("UUID('{}')", uuid::Uuid::from_slice(&b.bytes).unwrap_or_default())
        }
        Bson::Int64(i) => format!("Long('{i}')"),
        Bson::Decimal128(d) => format!("Decimal128('{d}')"),
        other => bson_json(other),
    }
}

#[cfg(test)]
mod tests {
    use mongodb::bson::{Binary, DateTime, Decimal128, RawDocumentBuf, Timestamp, doc, oid::ObjectId};

    use super::*;

    fn j(d: mongodb::bson::Document) -> String {
        let raw = RawDocumentBuf::from_document(&d).unwrap();
        let mut s = String::new();
        json(&mut s, RawBsonRef::Document(&raw));
        s
    }

    #[test]
    fn extended_json() {
        let oid = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        let s = j(doc! {
            "_id": oid,
            "s": "a\"b\\\n\u{1}",
            "i": 1,
            "l": 3_000_000_000i64,
            "d": 2.0,
            "f": 0.1,
            "n": Bson::Null,
            "t": true,
            "dt": DateTime::from_millis(1_706_702_400_000),
            "dec": "1.10".parse::<Decimal128>().unwrap(),
            "a": [1, {"x": [] }],
            "bin": Binary { subtype: BinarySubtype::Generic, bytes: vec![1, 2, 3] },
            "re": crate::parse::regex("a.b", "i"),
            "ts": Timestamp { time: 5, increment: 2 },
            "nan": f64::NAN,
        });
        assert_eq!(
            s,
            r#"{"_id": {"$oid": "65a1b2c3d4e5f60718293a4b"}, "s": "a\"b\\\n\u0001", "i": 1, "l": 3000000000, "d": 2.0, "f": 0.1, "n": null, "t": true, "dt": {"$date": "2024-01-31T12:00:00.000Z"}, "dec": {"$numberDecimal": "1.10"}, "a": [1, {"x": []}], "bin": {"$binary": {"base64": "AQID", "subType": "00"}}, "re": {"$regularExpression": {"pattern": "a.b", "options": "i"}}, "ts": {"$timestamp": {"t": 5, "i": 2}}, "nan": {"$numberDouble": "NaN"}}"#
        );
        // It reads back.
        let back = crate::parse::parse_value(&s).unwrap();
        let Bson::Document(back) = back else { panic!() };
        assert_eq!(back.get_object_id("_id").unwrap(), oid);
        assert_eq!(back.get_i64("l").unwrap(), 3_000_000_000);
        assert_eq!(back.get_datetime("dt").unwrap().timestamp_millis(), 1_706_702_400_000);
        assert_eq!(back.get_f64("d").unwrap(), 2.0);
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of(T_INT32 | T_NULL), (ValueKind::Int, "int"));
        assert_eq!(kind_of(T_INT32 | T_INT64), (ValueKind::Int, "long"));
        assert_eq!(kind_of(T_INT32 | T_DOUBLE), (ValueKind::Float, "double"));
        assert_eq!(kind_of(T_DOC | T_ARR), (ValueKind::Json, "object/array"));
        assert_eq!(kind_of(T_STRING | T_INT32), (ValueKind::Text, "mixed"));
        assert_eq!(kind_of(0), (ValueKind::Text, "null"));
        assert_eq!(type_names(T_STRING | T_NULL), "string | null");
    }

    #[test]
    fn rows_from_documents() {
        use std::sync::Arc;

        use sag_core::{Cell, ExecContext, Run};
        let docs: Vec<RawDocumentBuf> = [
            doc! {"_id": 1, "name": "a", "score": 1.5, "tags": ["x"]},
            doc! {"name": "b", "_id": 2, "extra": true},
            doc! {"_id": 3, "late": "z", "name": "c"},
        ]
        .iter()
        .map(|d| RawDocumentBuf::from_document(d).unwrap())
        .collect();
        let mut s = Sampler::default();
        for d in &docs[..2] {
            s.add(d);
        }
        let shape = s.shape(false);
        let names: Vec<&str> = shape.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["_id", "name", "score", "tags", "extra", OTHER]);
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run, "x");
        let mut w = ctx.rows(shape.columns.clone());
        let rs = w.result().clone();
        let mut dw = DocWriter::new(shape);
        for d in &docs {
            assert!(dw.write(&mut w, d));
        }
        w.finish(false);
        let snap = rs.snapshot();
        assert_eq!(snap.rows, 3);
        assert_eq!(snap.cell(0, 0), Cell::Int(1));
        assert_eq!(snap.cell(1, 1), Cell::Text("b"));
        assert_eq!(snap.cell(0, 2), Cell::Float(1.5));
        assert_eq!(snap.cell(0, 3), Cell::Text("[\"x\"]"));
        assert_eq!(snap.cell(1, 4), Cell::Bool(true));
        assert_eq!(snap.cell(1, 2), Cell::Null);
        assert_eq!(snap.cell(2, 5), Cell::Text("{\"late\": \"z\"}"));
        assert_eq!(snap.cell(0, 5), Cell::Null);
    }
}
