//! PostgreSQL type ids: names, value kinds and how to decode their text form.

use sag_core::ValueKind;

/// How a column's text values are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decode {
    Int,
    Float,
    Bool,
    Bytea,
    Text,
}

/// Name and kind of a built-in type, by oid.
pub fn builtin(oid: u32) -> Option<(&'static str, ValueKind)> {
    use ValueKind::*;
    Some(match oid {
        16 => ("bool", Bool),
        17 => ("bytea", Binary),
        18 => ("char", Text),
        19 => ("name", Text),
        20 => ("int8", Int),
        21 => ("int2", Int),
        23 => ("int4", Int),
        24 => ("regproc", Text),
        25 => ("text", Text),
        26 => ("oid", Int),
        27 => ("tid", Text),
        28 => ("xid", Int),
        29 => ("cid", Int),
        114 => ("json", Json),
        142 => ("xml", Text),
        194 => ("pg_node_tree", Text),
        600 => ("point", Other),
        601 => ("lseg", Other),
        602 => ("path", Other),
        603 => ("box", Other),
        604 => ("polygon", Other),
        628 => ("line", Other),
        650 => ("cidr", Text),
        700 => ("float4", Float),
        701 => ("float8", Float),
        705 => ("unknown", Text),
        718 => ("circle", Other),
        774 => ("macaddr8", Text),
        790 => ("money", Decimal),
        829 => ("macaddr", Text),
        869 => ("inet", Text),
        1033 => ("aclitem", Text),
        1042 => ("bpchar", Text),
        1043 => ("varchar", Text),
        1082 => ("date", Date),
        1083 => ("time", Time),
        1114 => ("timestamp", Timestamp),
        1184 => ("timestamptz", Timestamp),
        1186 => ("interval", Interval),
        1266 => ("timetz", Time),
        1560 => ("bit", Text),
        1562 => ("varbit", Text),
        1700 => ("numeric", Decimal),
        1790 => ("refcursor", Text),
        2202 => ("regprocedure", Text),
        2203 => ("regoper", Text),
        2204 => ("regoperator", Text),
        2205 => ("regclass", Text),
        2206 => ("regtype", Text),
        2249 => ("record", Other),
        2275 => ("cstring", Text),
        2278 => ("void", Text),
        2950 => ("uuid", Uuid),
        3220 => ("pg_lsn", Text),
        3361 => ("pg_ndistinct", Text),
        3402 => ("pg_dependencies", Text),
        3614 => ("tsvector", Text),
        3615 => ("tsquery", Text),
        3734 => ("regconfig", Text),
        3769 => ("regdictionary", Text),
        3802 => ("jsonb", Json),
        4072 => ("jsonpath", Text),
        4089 => ("regnamespace", Text),
        4096 => ("regrole", Text),
        5038 => ("pg_snapshot", Text),
        3904 => ("int4range", Other),
        3906 => ("numrange", Other),
        3908 => ("tsrange", Other),
        3910 => ("tstzrange", Other),
        3912 => ("daterange", Other),
        3926 => ("int8range", Other),
        4451 => ("int4multirange", Other),
        4532 => ("nummultirange", Other),
        4533 => ("tsmultirange", Other),
        4534 => ("tstzmultirange", Other),
        4535 => ("datemultirange", Other),
        4536 => ("int8multirange", Other),
        // Arrays of the common types.
        1000 => ("bool[]", Other),
        1001 => ("bytea[]", Other),
        1005 => ("int2[]", Other),
        1007 => ("int4[]", Other),
        1009 => ("text[]", Other),
        1014 => ("bpchar[]", Other),
        1015 => ("varchar[]", Other),
        1016 => ("int8[]", Other),
        1021 => ("float4[]", Other),
        1022 => ("float8[]", Other),
        1028 => ("oid[]", Other),
        1115 => ("timestamp[]", Other),
        1182 => ("date[]", Other),
        1185 => ("timestamptz[]", Other),
        1231 => ("numeric[]", Other),
        199 => ("json[]", Other),
        3807 => ("jsonb[]", Other),
        2951 => ("uuid[]", Other),
        1034 => ("aclitem[]", Other),
        1263 => ("cstring[]", Other),
        _ => return None,
    })
}

/// Kind for a type category letter from `pg_type.typcategory`.
pub fn kind_for_category(cat: &str) -> ValueKind {
    match cat {
        "B" => ValueKind::Bool,
        "N" => ValueKind::Decimal,
        "D" => ValueKind::Timestamp,
        "T" => ValueKind::Interval,
        "S" | "E" | "I" => ValueKind::Text,
        _ => ValueKind::Other,
    }
}

pub fn decode_for(oid: u32, kind: ValueKind) -> Decode {
    match oid {
        20 | 21 | 23 | 26 | 28 | 29 => Decode::Int,
        700 | 701 => Decode::Float,
        16 => Decode::Bool,
        17 => Decode::Bytea,
        _ => match kind {
            ValueKind::Bool => Decode::Bool,
            _ => Decode::Text,
        },
    }
}

/// Parses an ASCII integer. `None` on anything unexpected (the caller keeps the text).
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
    let mut v: i64 = 0;
    for &c in digits {
        let d = c.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v.checked_mul(10)?;
        v = if neg { v.checked_sub(d as i64)? } else { v.checked_add(d as i64)? };
    }
    Some(v)
}

/// Decodes bytea's hex output (`\x…`). `None` for the old escape format.
pub fn decode_bytea(b: &[u8]) -> Option<Vec<u8>> {
    let hex = b.strip_prefix(b"\\x")?;
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_chunks::<2>().0 {
        let h = (pair[0] as char).to_digit(16)?;
        let l = (pair[1] as char).to_digit(16)?;
        out.push((h * 16 + l) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints() {
        assert_eq!(parse_i64(b"0"), Some(0));
        assert_eq!(parse_i64(b"-9223372036854775808"), Some(i64::MIN));
        assert_eq!(parse_i64(b"9223372036854775807"), Some(i64::MAX));
        assert_eq!(parse_i64(b"9223372036854775808"), None);
        assert_eq!(parse_i64(b"12a"), None);
        assert_eq!(parse_i64(b""), None);
    }

    #[test]
    fn bytea() {
        assert_eq!(decode_bytea(b"\\xdeadBEEF"), Some(vec![0xde, 0xad, 0xbe, 0xef]));
        assert_eq!(decode_bytea(b"\\x"), Some(vec![]));
        assert_eq!(decode_bytea(b"abc"), None);
    }
}
