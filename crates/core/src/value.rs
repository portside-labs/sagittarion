//! Values.
//!
//! [`Cell`] is a borrowed view of one stored value, returned by the result storage without copying.
//! [`Value`] is the owned form used for edits and for values that do not fit a typed column.

use serde::{Deserialize, Serialize};

/// What a column holds, as far as display, alignment and sorting are concerned.
///
/// Drivers map their native types onto this; the declared type name is kept separately in
/// [`crate::ColumnMeta::type_name`]. Values whose exact text matters (decimals, big integers, timestamps)
/// are stored as text and only *classified* here, so nothing is ever rounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ValueKind {
    Bool,
    /// Integers of any width. Stored natively when they fit in i64, as text otherwise.
    Int,
    /// Binary floating point.
    Float,
    /// Exact numerics (NUMERIC, DECIMAL, MONEY), kept as text.
    Decimal,
    #[default]
    Text,
    Json,
    Date,
    Time,
    Timestamp,
    Interval,
    Uuid,
    Binary,
    /// Arrays, structs, documents, geometry...
    Other,
}

impl ValueKind {
    /// Right-aligned in the grid.
    pub fn is_numeric(self) -> bool {
        matches!(self, ValueKind::Int | ValueKind::Float | ValueKind::Decimal)
    }

    pub fn is_temporal(self) -> bool {
        matches!(self, ValueKind::Date | ValueKind::Time | ValueKind::Timestamp | ValueKind::Interval)
    }

    /// Best-effort classification of a SQL type name. Drivers with real type ids should map those instead.
    pub fn from_type_name(name: &str) -> ValueKind {
        let t = name.trim().to_ascii_lowercase();
        let base = t.split(['(', ' ']).next().unwrap_or("");
        if t.ends_with("[]") || t.starts_with("array") || t.starts_with('_') {
            return ValueKind::Other;
        }
        match base {
            "bool" | "boolean" | "bit" => ValueKind::Bool,
            "int" | "int2" | "int4" | "int8" | "integer" | "smallint" | "bigint" | "tinyint" | "mediumint"
            | "serial" | "bigserial" | "smallserial" | "int16" | "int32" | "int64" | "int128" | "int256" | "uint8"
            | "uint16" | "uint32" | "uint64" | "uint128" | "uint256" | "hugeint" | "uhugeint" | "ubigint"
            | "uinteger" | "usmallint" | "utinyint" | "long" | "short" | "byte" | "oid" | "year" => ValueKind::Int,
            "real" | "float" | "float4" | "float8" | "double" | "float32" | "float64" | "binary_float"
            | "binary_double" => ValueKind::Float,
            "numeric" | "decimal" | "money" | "smallmoney" | "number" | "decimal32" | "decimal64" | "decimal128"
            | "decimal256" | "fixed" | "dec" => ValueKind::Decimal,
            "json" | "jsonb" | "variant" | "object" => ValueKind::Json,
            "date" | "date32" => ValueKind::Date,
            "time" | "timetz" => ValueKind::Time,
            "timestamp" | "timestamptz" | "datetime" | "datetime2" | "datetimeoffset" | "smalldatetime"
            | "datetime64" | "timestamp_ltz" | "timestamp_ntz" | "timestamp_tz" | "timestamp_s" | "timestamp_ms"
            | "timestamp_ns" => ValueKind::Timestamp,
            "interval" => ValueKind::Interval,
            "uuid" | "uniqueidentifier" => ValueKind::Uuid,
            "bytea" | "blob" | "binary" | "varbinary" | "image" | "longblob" | "mediumblob" | "tinyblob" | "bytes" => {
                ValueKind::Binary
            }
            "char" | "varchar" | "text" | "nchar" | "nvarchar" | "ntext" | "string" | "character" | "name"
            | "citext" | "bpchar" | "longtext" | "mediumtext" | "tinytext" | "clob" | "enum" | "set"
            | "fixedstring" | "lowcardinality" | "xml" | "inet" | "cidr" | "macaddr" => ValueKind::Text,
            "double precision" => ValueKind::Float,
            _ => {
                if t.starts_with("double") {
                    ValueKind::Float
                } else if t.starts_with("timestamp") || t.starts_with("datetime") {
                    ValueKind::Timestamp
                } else if t.starts_with("time") {
                    ValueKind::Time
                } else if t.starts_with("character") || t.contains("char") || t.contains("text") {
                    ValueKind::Text
                } else if t.contains("int") {
                    ValueKind::Int
                } else if t.starts_with("nullable(") || t.starts_with("lowcardinality(") {
                    // ClickHouse wrappers: classify the inner type.
                    let inner = t.split_once('(').map(|x| x.1).unwrap_or("").trim_end_matches(')');
                    ValueKind::from_type_name(inner)
                } else {
                    ValueKind::Other
                }
            }
        }
    }

    /// One-character glyph for the column header.
    pub fn glyph(self) -> &'static str {
        match self {
            ValueKind::Bool => "◐",
            ValueKind::Int | ValueKind::Float | ValueKind::Decimal => "#",
            ValueKind::Text => "T",
            ValueKind::Json | ValueKind::Other => "{}",
            ValueKind::Date | ValueKind::Time | ValueKind::Timestamp | ValueKind::Interval => "◷",
            ValueKind::Uuid => "id",
            ValueKind::Binary => "01",
        }
    }
}

/// A borrowed value, as read from storage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cell<'a> {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Text(&'a str),
    Bytes(&'a [u8]),
}

impl<'a> Cell<'a> {
    pub fn is_null(&self) -> bool {
        matches!(self, Cell::Null)
    }

    pub fn to_value(&self) -> Value {
        match *self {
            Cell::Null => Value::Null,
            Cell::Bool(b) => Value::Bool(b),
            Cell::Int(i) => Value::Int(i),
            Cell::UInt(u) => Value::UInt(u),
            Cell::Float(f) => Value::Float(f),
            Cell::Text(s) => Value::Text(s.to_string()),
            Cell::Bytes(b) => Value::Bytes(b.to_vec()),
        }
    }

    /// The text a cell copies as, and the text an editor starts from. NULL is the empty string.
    pub fn to_plain(&self) -> String {
        match *self {
            Cell::Null => String::new(),
            Cell::Bool(b) => if b { "true" } else { "false" }.to_string(),
            Cell::Int(i) => i.to_string(),
            Cell::UInt(u) => u.to_string(),
            Cell::Float(f) => crate::format::float_to_string(f),
            Cell::Text(s) => s.to_string(),
            Cell::Bytes(b) => crate::format::bytes_to_hex(b),
        }
    }

    /// Numeric value for sorting, when the cell is a number or text that parses as one.
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Cell::Int(i) => Some(i as f64),
            Cell::UInt(u) => Some(u as f64),
            Cell::Float(f) => Some(f),
            Cell::Bool(b) => Some(b as i64 as f64),
            Cell::Text(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }
}

/// An owned value.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    /// The column's default (an insert that leaves a column out).
    Default,
}

impl Value {
    pub fn as_cell(&self) -> Cell<'_> {
        match self {
            Value::Null | Value::Default => Cell::Null,
            Value::Bool(b) => Cell::Bool(*b),
            Value::Int(i) => Cell::Int(*i),
            Value::UInt(u) => Cell::UInt(*u),
            Value::Float(f) => Cell::Float(*f),
            Value::Text(s) => Cell::Text(s),
            Value::Bytes(b) => Cell::Bytes(b),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn to_plain(&self) -> String {
        self.as_cell().to_plain()
    }

    /// Parses what the user typed into a cell editor, guided by the column kind.
    /// Text that does not parse for a numeric column is kept as text and left to the database to reject.
    pub fn parse_input(text: &str, kind: ValueKind) -> Value {
        match kind {
            ValueKind::Int => {
                text.trim().parse::<i64>().map(Value::Int).unwrap_or_else(|_| Value::Text(text.to_string()))
            }
            ValueKind::Float => {
                text.trim().parse::<f64>().map(Value::Float).unwrap_or_else(|_| Value::Text(text.to_string()))
            }
            ValueKind::Bool => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" | "y" => Value::Bool(true),
                "false" | "f" | "0" | "no" | "n" => Value::Bool(false),
                _ => Value::Text(text.to_string()),
            },
            ValueKind::Binary => {
                crate::format::hex_to_bytes(text).map(Value::Bytes).unwrap_or_else(|| Value::Text(text.to_string()))
            }
            _ => Value::Text(text.to_string()),
        }
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Text(s.to_string())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Text(s)
    }
}
impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Value::Int(i)
    }
}
impl From<f64> for Value {
    fn from(f: f64) -> Self {
        Value::Float(f)
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(o: Option<T>) -> Self {
        o.map(Into::into).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_type_names() {
        assert_eq!(ValueKind::from_type_name("integer"), ValueKind::Int);
        assert_eq!(ValueKind::from_type_name("character varying(255)"), ValueKind::Text);
        assert_eq!(ValueKind::from_type_name("numeric(10,2)"), ValueKind::Decimal);
        assert_eq!(ValueKind::from_type_name("timestamp with time zone"), ValueKind::Timestamp);
        assert_eq!(ValueKind::from_type_name("double precision"), ValueKind::Float);
        assert_eq!(ValueKind::from_type_name("Nullable(UInt64)"), ValueKind::Int);
        assert_eq!(ValueKind::from_type_name("int4[]"), ValueKind::Other);
        assert_eq!(ValueKind::from_type_name("jsonb"), ValueKind::Json);
    }

    #[test]
    fn parses_input() {
        assert_eq!(Value::parse_input("42", ValueKind::Int), Value::Int(42));
        assert_eq!(Value::parse_input("4x", ValueKind::Int), Value::Text("4x".into()));
        assert_eq!(Value::parse_input("yes", ValueKind::Bool), Value::Bool(true));
    }
}
