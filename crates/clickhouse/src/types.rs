//! ClickHouse type names → value kinds and how cells are stored.

use sag_core::{ColumnMeta, ValueKind};

/// How the cells of a column are parsed from TSV and stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Signed integer that fits in i64.
    Int,
    /// Unsigned integer that fits in u64.
    UInt,
    Float,
    Bool,
    /// Kept as (unescaped) text: decimals, big integers, dates, strings, composites...
    Text,
}

/// A parsed column type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeInfo {
    pub kind: ValueKind,
    pub plan: Plan,
    pub nullable: bool,
}

/// Removes `Nullable(...)` and `LowCardinality(...)` wrappers, reporting whether NULL is possible.
pub fn unwrap_type(mut t: &str) -> (&str, bool) {
    let mut nullable = false;
    loop {
        t = t.trim();
        if let Some(inner) = strip_wrapper(t, "Nullable") {
            nullable = true;
            t = inner;
        } else if let Some(inner) = strip_wrapper(t, "LowCardinality") {
            t = inner;
        } else {
            return (t, nullable);
        }
    }
}

fn strip_wrapper<'a>(t: &'a str, name: &str) -> Option<&'a str> {
    t.strip_prefix(name)?.trim_start().strip_prefix('(')?.strip_suffix(')')
}

/// The first top-level argument of a parametrised type: `SimpleAggregateFunction(sum, UInt64)` → args.
fn type_args(t: &str) -> Vec<&str> {
    let Some(open) = t.find('(') else { return Vec::new() };
    let Some(inner) = t[open + 1..].strip_suffix(')') else { return Vec::new() };
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote = false;
    let mut start = 0;
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if quote {
            if c == b'\\' {
                i += 1;
            } else if c == b'\'' {
                quote = false;
            }
        } else {
            match c {
                b'\'' => quote = true,
                b'(' => depth += 1,
                b')' => depth -= 1,
                b',' if depth == 0 => {
                    out.push(inner[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    out.push(inner[start..].trim());
    out
}

/// Classifies a ClickHouse type name.
pub fn classify(type_name: &str) -> TypeInfo {
    let (t, nullable) = unwrap_type(type_name);
    let base = t.split('(').next().unwrap_or("").trim();
    let (kind, plan) = match base {
        "Int8" | "Int16" | "Int32" | "Int64" => (ValueKind::Int, Plan::Int),
        "UInt8" | "UInt16" | "UInt32" | "UInt64" => (ValueKind::Int, Plan::UInt),
        "Int128" | "Int256" | "UInt128" | "UInt256" => (ValueKind::Int, Plan::Text),
        "Float32" | "Float64" | "BFloat16" => (ValueKind::Float, Plan::Float),
        "Bool" | "Boolean" => (ValueKind::Bool, Plan::Bool),
        "Decimal" | "Decimal32" | "Decimal64" | "Decimal128" | "Decimal256" => (ValueKind::Decimal, Plan::Text),
        "String" | "FixedString" | "Enum" | "Enum8" | "Enum16" | "IPv4" | "IPv6" | "Nothing" => {
            (ValueKind::Text, Plan::Text)
        }
        "Date" | "Date32" => (ValueKind::Date, Plan::Text),
        "DateTime" | "DateTime32" | "DateTime64" => (ValueKind::Timestamp, Plan::Text),
        "Time" | "Time64" => (ValueKind::Time, Plan::Text),
        "UUID" => (ValueKind::Uuid, Plan::Text),
        "JSON" | "Object" => (ValueKind::Json, Plan::Text),
        "SimpleAggregateFunction" => {
            let args = type_args(t);
            return match args.get(1) {
                Some(inner) => {
                    let mut info = classify(inner);
                    info.nullable |= nullable;
                    info
                }
                None => TypeInfo { kind: ValueKind::Other, plan: Plan::Text, nullable },
            };
        }
        b if b.starts_with("Interval") => (ValueKind::Interval, Plan::Text),
        // Array, Map, Tuple, Nested, Variant, Dynamic, geo types, AggregateFunction states...
        _ => (ValueKind::Other, Plan::Text),
    };
    TypeInfo { kind, plan, nullable }
}

/// Column metadata for a result column.
pub fn column_meta(name: &str, type_name: &str) -> (ColumnMeta, Plan) {
    let info = classify(type_name);
    let mut meta = ColumnMeta::new(name, type_name, info.kind);
    meta.nullable = Some(info.nullable);
    (meta, info.plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps() {
        assert_eq!(unwrap_type("LowCardinality(Nullable(String))"), ("String", true));
        assert_eq!(unwrap_type("Nullable(Decimal(18, 3))"), ("Decimal(18, 3)", true));
        assert_eq!(unwrap_type("LowCardinality(String)"), ("String", false));
        assert_eq!(unwrap_type("Array(Nullable(String))"), ("Array(Nullable(String))", false));
    }

    #[test]
    fn classifies() {
        let c = |t: &str| {
            let i = classify(t);
            (i.kind, i.plan, i.nullable)
        };
        assert_eq!(c("Int32"), (ValueKind::Int, Plan::Int, false));
        assert_eq!(c("UInt64"), (ValueKind::Int, Plan::UInt, false));
        assert_eq!(c("Nullable(UInt8)"), (ValueKind::Int, Plan::UInt, true));
        assert_eq!(c("Int128"), (ValueKind::Int, Plan::Text, false));
        assert_eq!(c("UInt256"), (ValueKind::Int, Plan::Text, false));
        assert_eq!(c("Float32"), (ValueKind::Float, Plan::Float, false));
        assert_eq!(c("Bool"), (ValueKind::Bool, Plan::Bool, false));
        assert_eq!(c("Decimal(18, 3)"), (ValueKind::Decimal, Plan::Text, false));
        assert_eq!(c("Decimal128(4)"), (ValueKind::Decimal, Plan::Text, false));
        assert_eq!(c("LowCardinality(Nullable(String))"), (ValueKind::Text, Plan::Text, true));
        assert_eq!(c("FixedString(16)"), (ValueKind::Text, Plan::Text, false));
        assert_eq!(c("Date32"), (ValueKind::Date, Plan::Text, false));
        assert_eq!(c("DateTime64(3, 'Europe/Amsterdam')"), (ValueKind::Timestamp, Plan::Text, false));
        assert_eq!(c("DateTime('UTC')"), (ValueKind::Timestamp, Plan::Text, false));
        assert_eq!(c("UUID"), (ValueKind::Uuid, Plan::Text, false));
        assert_eq!(c("Array(UInt8)"), (ValueKind::Other, Plan::Text, false));
        assert_eq!(c("Map(String, UInt64)"), (ValueKind::Other, Plan::Text, false));
        assert_eq!(c("Tuple(a Int32, b String)"), (ValueKind::Other, Plan::Text, false));
        assert_eq!(c("Enum8('a' = 1, 'b' = 2)"), (ValueKind::Text, Plan::Text, false));
        assert_eq!(c("IntervalSecond"), (ValueKind::Interval, Plan::Text, false));
        assert_eq!(c("Nullable(Nothing)"), (ValueKind::Text, Plan::Text, true));
        assert_eq!(c("SimpleAggregateFunction(sum, UInt64)"), (ValueKind::Int, Plan::UInt, false));
        assert_eq!(c("AggregateFunction(uniq, String)"), (ValueKind::Other, Plan::Text, false));
        assert_eq!(c("JSON"), (ValueKind::Json, Plan::Text, false));
        assert_eq!(c("IPv6"), (ValueKind::Text, Plan::Text, false));
    }

    #[test]
    fn splits_type_args() {
        assert_eq!(type_args("Enum8('a,b' = 1, 'c' = 2)"), vec!["'a,b' = 1", "'c' = 2"]);
        assert_eq!(type_args("Map(String, Array(Tuple(Int8, String)))"), vec!["String", "Array(Tuple(Int8, String))"]);
    }
}
