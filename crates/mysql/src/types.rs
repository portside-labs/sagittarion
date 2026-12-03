//! MySQL column metadata → value kinds and how text-protocol cells are stored.

use mysql_async::Column;
use mysql_async::consts::{ColumnFlags, ColumnType};
use sag_core::{ColumnMeta, ColumnSource, TableRef, ValueKind};

/// The `binary` character set: the column holds bytes, not text.
pub const BINARY_CHARSET: u16 = 63;

/// How the cells of a column are parsed and stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Int,
    /// Unsigned BIGINT: may not fit in i64.
    UInt,
    Float,
    /// BIT(1).
    Bool,
    /// BIT(n): big-endian bytes, stored as an unsigned integer.
    Bit,
    Text,
    Bytes,
}

/// Kind, plan and declared type name for a result column.
pub fn classify(column_type: ColumnType, flags: ColumnFlags, charset: u16, length: u32) -> (ValueKind, Plan, String) {
    use ColumnType::*;
    let unsigned = flags.contains(ColumnFlags::UNSIGNED_FLAG);
    let binary = charset == BINARY_CHARSET;
    let int = |name: &str| {
        let n = if unsigned { format!("{name} UNSIGNED") } else { name.to_string() };
        (ValueKind::Int, Plan::Int, n)
    };
    match column_type {
        MYSQL_TYPE_TINY => int("TINYINT"),
        MYSQL_TYPE_SHORT => int("SMALLINT"),
        MYSQL_TYPE_INT24 => int("MEDIUMINT"),
        MYSQL_TYPE_LONG => int("INT"),
        MYSQL_TYPE_LONGLONG if unsigned => (ValueKind::Int, Plan::UInt, "BIGINT UNSIGNED".into()),
        MYSQL_TYPE_LONGLONG => int("BIGINT"),
        MYSQL_TYPE_YEAR => (ValueKind::Int, Plan::Int, "YEAR".into()),
        MYSQL_TYPE_FLOAT => (ValueKind::Float, Plan::Float, "FLOAT".into()),
        MYSQL_TYPE_DOUBLE => (ValueKind::Float, Plan::Float, "DOUBLE".into()),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => (ValueKind::Decimal, Plan::Text, "DECIMAL".into()),
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => (ValueKind::Date, Plan::Text, "DATE".into()),
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => (ValueKind::Time, Plan::Text, "TIME".into()),
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => (ValueKind::Timestamp, Plan::Text, "DATETIME".into()),
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => (ValueKind::Timestamp, Plan::Text, "TIMESTAMP".into()),
        MYSQL_TYPE_BIT if length <= 1 => (ValueKind::Bool, Plan::Bool, "BIT(1)".into()),
        MYSQL_TYPE_BIT => (ValueKind::Int, Plan::Bit, format!("BIT({length})")),
        MYSQL_TYPE_JSON => (ValueKind::Json, Plan::Text, "JSON".into()),
        MYSQL_TYPE_ENUM => (ValueKind::Text, Plan::Text, "ENUM".into()),
        MYSQL_TYPE_SET => (ValueKind::Text, Plan::Text, "SET".into()),
        MYSQL_TYPE_NULL => (ValueKind::Text, Plan::Text, "NULL".into()),
        MYSQL_TYPE_GEOMETRY => (ValueKind::Binary, Plan::Bytes, "GEOMETRY".into()),
        MYSQL_TYPE_VECTOR => (ValueKind::Binary, Plan::Bytes, "VECTOR".into()),
        MYSQL_TYPE_STRING | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR if flags.contains(ColumnFlags::ENUM_FLAG) => {
            (ValueKind::Text, Plan::Text, "ENUM".into())
        }
        MYSQL_TYPE_STRING | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR if flags.contains(ColumnFlags::SET_FLAG) => {
            (ValueKind::Text, Plan::Text, "SET".into())
        }
        MYSQL_TYPE_STRING if binary => (ValueKind::Binary, Plan::Bytes, "BINARY".into()),
        MYSQL_TYPE_STRING => (ValueKind::Text, Plan::Text, "CHAR".into()),
        MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR if binary => (ValueKind::Binary, Plan::Bytes, "VARBINARY".into()),
        MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR => (ValueKind::Text, Plan::Text, "VARCHAR".into()),
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB if binary => {
            (ValueKind::Binary, Plan::Bytes, blob_name(length).into())
        }
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            (ValueKind::Text, Plan::Text, "TEXT".into())
        }
        _ if binary => (ValueKind::Binary, Plan::Bytes, format!("{column_type:?}")),
        _ => (ValueKind::Text, Plan::Text, format!("{column_type:?}")),
    }
}

fn blob_name(length: u32) -> &'static str {
    match length {
        0..=255 => "TINYBLOB",
        256..=65_535 => "BLOB",
        65_536..=16_777_215 => "MEDIUMBLOB",
        _ => "LONGBLOB",
    }
}

/// Column metadata for a result column, with where it was read from (for editing results in place).
pub fn column_meta(c: &Column) -> (ColumnMeta, Plan) {
    let (kind, plan, type_name) = classify(c.column_type(), c.flags(), c.character_set(), c.column_length());
    let mut meta = ColumnMeta::new(c.name_str(), type_name, kind);
    meta.nullable = Some(!c.flags().contains(ColumnFlags::NOT_NULL_FLAG));
    let org_table = c.org_table_str();
    let org_name = c.org_name_str();
    if !org_table.is_empty() && !org_name.is_empty() {
        let schema = c.schema_str();
        let schema = if schema.is_empty() { None } else { Some(schema.as_ref()) };
        meta.source =
            Some(ColumnSource { table: TableRef::new(schema, org_table.as_ref()), column: org_name.into_owned() });
    }
    (meta, plan)
}

/// Kind of a table column from `information_schema.COLUMNS` (`DATA_TYPE`, `COLUMN_TYPE`).
pub fn kind_from_declared(data_type: &str, column_type: &str) -> ValueKind {
    let dt = data_type.trim().to_ascii_lowercase();
    match dt.as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "year" => ValueKind::Int,
        "float" | "double" | "real" | "double precision" => ValueKind::Float,
        "decimal" | "numeric" | "dec" | "fixed" => ValueKind::Decimal,
        "date" => ValueKind::Date,
        "time" => ValueKind::Time,
        "datetime" | "timestamp" => ValueKind::Timestamp,
        "bit" => {
            if column_type.trim().eq_ignore_ascii_case("bit(1)") {
                ValueKind::Bool
            } else {
                ValueKind::Int
            }
        }
        "json" => ValueKind::Json,
        "uuid" => ValueKind::Uuid,
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" | "geometry" | "point"
        | "linestring" | "polygon" | "multipoint" | "multilinestring" | "multipolygon" | "geometrycollection"
        | "geomcollection" | "vector" => ValueKind::Binary,
        _ => ValueKind::Text,
    }
}

/// Parses a signed decimal integer without going through `str`.
#[inline]
pub fn parse_i64(b: &[u8]) -> Option<i64> {
    let (neg, digits) = match b.first()? {
        b'-' => (true, &b[1..]),
        b'+' => (false, &b[1..]),
        _ => (false, b),
    };
    if digits.is_empty() || digits.len() > 19 {
        return None;
    }
    let mut v: u64 = 0;
    for &d in digits {
        let d = d.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v * 10 + d as u64;
    }
    if neg {
        if v > i64::MAX as u64 + 1 { None } else { Some((v as i64).wrapping_neg()) }
    } else if v > i64::MAX as u64 {
        None
    } else {
        Some(v as i64)
    }
}

/// Parses an unsigned decimal integer without going through `str`.
#[inline]
pub fn parse_u64(b: &[u8]) -> Option<u64> {
    if b.is_empty() || b.len() > 20 {
        return None;
    }
    let mut v: u64 = 0;
    for &d in b {
        let d = d.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(d as u64)?;
    }
    Some(v)
}

/// A BIT value as sent by the server: big-endian bytes.
#[inline]
pub fn bits_to_u64(b: &[u8]) -> Option<u64> {
    if b.len() > 8 {
        return None;
    }
    Some(b.iter().fold(0u64, |acc, &x| (acc << 8) | x as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ColumnType::*;

    fn k(t: ColumnType, flags: ColumnFlags, charset: u16, len: u32) -> (ValueKind, Plan, String) {
        classify(t, flags, charset, len)
    }

    #[test]
    fn classifies_columns() {
        let none = ColumnFlags::empty();
        let unsigned = ColumnFlags::UNSIGNED_FLAG;
        assert_eq!(k(MYSQL_TYPE_LONG, none, 63, 11), (ValueKind::Int, Plan::Int, "INT".into()));
        assert_eq!(k(MYSQL_TYPE_LONG, unsigned, 63, 10), (ValueKind::Int, Plan::Int, "INT UNSIGNED".into()));
        assert_eq!(k(MYSQL_TYPE_LONGLONG, unsigned, 63, 20), (ValueKind::Int, Plan::UInt, "BIGINT UNSIGNED".into()));
        assert_eq!(k(MYSQL_TYPE_DOUBLE, none, 63, 22).1, Plan::Float);
        assert_eq!(k(MYSQL_TYPE_NEWDECIMAL, none, 63, 12).0, ValueKind::Decimal);
        assert_eq!(k(MYSQL_TYPE_DATETIME, none, 63, 19).0, ValueKind::Timestamp);
        assert_eq!(k(MYSQL_TYPE_TIMESTAMP, none, 63, 19).0, ValueKind::Timestamp);
        assert_eq!(k(MYSQL_TYPE_DATE, none, 63, 10).0, ValueKind::Date);
        assert_eq!(k(MYSQL_TYPE_TIME, none, 63, 10).0, ValueKind::Time);
        assert_eq!(k(MYSQL_TYPE_BIT, unsigned, 63, 1), (ValueKind::Bool, Plan::Bool, "BIT(1)".into()));
        assert_eq!(k(MYSQL_TYPE_BIT, unsigned, 63, 8), (ValueKind::Int, Plan::Bit, "BIT(8)".into()));
        // JSON is sent with the binary character set but is text.
        assert_eq!(k(MYSQL_TYPE_JSON, none, 63, 0), (ValueKind::Json, Plan::Text, "JSON".into()));
        assert_eq!(k(MYSQL_TYPE_STRING, ColumnFlags::ENUM_FLAG, 255, 4).2, "ENUM");
        assert_eq!(k(MYSQL_TYPE_STRING, ColumnFlags::SET_FLAG, 255, 4).2, "SET");
        assert_eq!(k(MYSQL_TYPE_VAR_STRING, none, 255, 1020), (ValueKind::Text, Plan::Text, "VARCHAR".into()));
        assert_eq!(k(MYSQL_TYPE_VAR_STRING, none, 63, 16), (ValueKind::Binary, Plan::Bytes, "VARBINARY".into()));
        assert_eq!(k(MYSQL_TYPE_STRING, none, 63, 16), (ValueKind::Binary, Plan::Bytes, "BINARY".into()));
        assert_eq!(k(MYSQL_TYPE_BLOB, none, 63, 65_535), (ValueKind::Binary, Plan::Bytes, "BLOB".into()));
        assert_eq!(k(MYSQL_TYPE_BLOB, none, 255, 262_140), (ValueKind::Text, Plan::Text, "TEXT".into()));
        assert_eq!(k(MYSQL_TYPE_GEOMETRY, none, 63, 0).0, ValueKind::Binary);
        assert_eq!(k(MYSQL_TYPE_NULL, none, 63, 0).0, ValueKind::Text);
    }

    #[test]
    fn declared_kinds() {
        assert_eq!(kind_from_declared("int", "int unsigned"), ValueKind::Int);
        assert_eq!(kind_from_declared("bit", "bit(1)"), ValueKind::Bool);
        assert_eq!(kind_from_declared("bit", "bit(7)"), ValueKind::Int);
        assert_eq!(kind_from_declared("varbinary", "varbinary(16)"), ValueKind::Binary);
        assert_eq!(kind_from_declared("enum", "enum('a','b')"), ValueKind::Text);
        assert_eq!(kind_from_declared("json", "json"), ValueKind::Json);
        assert_eq!(kind_from_declared("decimal", "decimal(10,2)"), ValueKind::Decimal);
        assert_eq!(kind_from_declared("uuid", "uuid"), ValueKind::Uuid);
    }

    #[test]
    fn parses_numbers() {
        assert_eq!(parse_i64(b"-128"), Some(-128));
        assert_eq!(parse_i64(b"-9223372036854775808"), Some(i64::MIN));
        assert_eq!(parse_i64(b"9223372036854775808"), None);
        assert_eq!(parse_u64(b"18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_u64(b"x"), None);
        assert_eq!(bits_to_u64(&[0x01, 0x02]), Some(258));
        assert_eq!(bits_to_u64(&[]), Some(0));
        assert_eq!(bits_to_u64(&[1; 9]), None);
    }
}
