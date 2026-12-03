//! Snowflake's JSON result format (`jsonv2`: every value a string or null) into columnar storage.
//!
//! Rows are deserialized straight into the [`RowWriter`] with a [`DeserializeSeed`]: values are borrowed
//! from the response body when they contain no escapes, and dates and times are formatted into a stack
//! buffer, so there is no allocation per cell.

use std::fmt;

use sag_core::{ColumnBuilder, ColumnMeta, RowWriter, ValueKind};
use serde::Deserialize;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// One entry of `resultSetMetaData.rowType`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RowType {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default)]
    pub scale: Option<i64>,
    #[serde(default)]
    pub precision: Option<i64>,
    #[serde(default)]
    pub length: Option<i64>,
    #[serde(default)]
    pub byte_length: Option<i64>,
    #[serde(default)]
    pub nullable: Option<bool>,
}

/// How a column's strings become values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conv {
    Int,
    Text,
    Real,
    Bool,
    Date,
    /// Fraction digits to show.
    Time(u8),
    TsNtz(u8),
    /// Shown in UTC with a `Z`: the session time zone is not known to a stateless API client.
    TsLtz(u8),
    TsTz(u8),
    Binary,
}

fn scale_of(rt: &RowType) -> u8 {
    rt.scale.unwrap_or(9).clamp(0, 9) as u8
}

/// Column metadata and converter for a `rowType` entry.
pub fn column(rt: &RowType) -> (ColumnMeta, Conv) {
    let ty = rt.ty.to_ascii_lowercase();
    let scale = scale_of(rt);
    let (type_name, kind, conv) = match ty.as_str() {
        "fixed" => {
            let s = rt.scale.unwrap_or(0);
            let p = rt.precision.unwrap_or(38);
            let name = format!("NUMBER({p},{s})");
            if s == 0 { (name, ValueKind::Int, Conv::Int) } else { (name, ValueKind::Decimal, Conv::Text) }
        }
        "real" => ("FLOAT".to_string(), ValueKind::Float, Conv::Real),
        "text" => {
            let name = match rt.length {
                Some(l) if l > 0 => format!("VARCHAR({l})"),
                _ => "VARCHAR".to_string(),
            };
            (name, ValueKind::Text, Conv::Text)
        }
        "boolean" => ("BOOLEAN".to_string(), ValueKind::Bool, Conv::Bool),
        "date" => ("DATE".to_string(), ValueKind::Date, Conv::Date),
        "time" => (format!("TIME({scale})"), ValueKind::Time, Conv::Time(scale)),
        "timestamp_ntz" => (format!("TIMESTAMP_NTZ({scale})"), ValueKind::Timestamp, Conv::TsNtz(scale)),
        "timestamp_ltz" => (format!("TIMESTAMP_LTZ({scale})"), ValueKind::Timestamp, Conv::TsLtz(scale)),
        "timestamp_tz" => (format!("TIMESTAMP_TZ({scale})"), ValueKind::Timestamp, Conv::TsTz(scale)),
        "binary" => {
            let name = match rt.length.or(rt.byte_length) {
                Some(l) if l > 0 => format!("BINARY({l})"),
                _ => "BINARY".to_string(),
            };
            (name, ValueKind::Binary, Conv::Binary)
        }
        "variant" | "object" | "array" => (ty.to_ascii_uppercase(), ValueKind::Json, Conv::Text),
        // GeoJSON by default (GEOGRAPHY_OUTPUT_FORMAT).
        "geography" | "geometry" => (ty.to_ascii_uppercase(), ValueKind::Json, Conv::Text),
        other => (other.to_ascii_uppercase(), ValueKind::from_type_name(other).max_text(), Conv::Text),
    };
    let mut meta = ColumnMeta::new(rt.name.clone(), type_name, kind);
    meta.nullable = rt.nullable;
    (meta, conv)
}

trait MaxText {
    fn max_text(self) -> ValueKind;
}

impl MaxText for ValueKind {
    /// Unknown types are stored as text, so classify them as something text can hold.
    fn max_text(self) -> ValueKind {
        match self {
            ValueKind::Int | ValueKind::Float | ValueKind::Bool | ValueKind::Binary => ValueKind::Other,
            k => k,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Date and time
// ---------------------------------------------------------------------------------------------------------

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `[-]secs[.fraction]` → (seconds floored, nanoseconds in `0..1e9`).
pub fn parse_epoch(s: &str) -> Option<(i64, u32)> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (int, frac) = match s.find('.') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    };
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let secs: i64 = if int.is_empty() { 0 } else { int.parse().ok()? };
    let mut nanos: u32 = 0;
    for (i, b) in frac.bytes().enumerate() {
        if !b.is_ascii_digit() {
            return None;
        }
        if i < 9 {
            nanos = nanos * 10 + (b - b'0') as u32;
        }
    }
    for _ in frac.len()..9 {
        nanos *= 10;
    }
    if !neg {
        Some((secs, nanos))
    } else if nanos == 0 {
        Some((-secs, 0))
    } else {
        Some((-secs - 1, 1_000_000_000 - nanos))
    }
}

/// A small stack buffer to format into.
pub struct Buf {
    b: [u8; 64],
    n: usize,
}

impl Default for Buf {
    fn default() -> Self {
        Buf { b: [0; 64], n: 0 }
    }
}

impl Buf {
    #[inline]
    fn clear(&mut self) {
        self.n = 0;
    }

    #[inline]
    fn byte(&mut self, c: u8) {
        if self.n < self.b.len() {
            self.b[self.n] = c;
            self.n += 1;
        }
    }

    /// `v` zero-padded to `width` digits.
    #[inline]
    fn num(&mut self, v: u64, width: usize) {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        let mut v = v;
        loop {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        let digits = tmp.len() - i;
        for _ in digits..width {
            self.byte(b'0');
        }
        for &c in &tmp[i..] {
            self.byte(c);
        }
    }

    fn date(&mut self, days: i64) {
        let (y, m, d) = civil_from_days(days);
        if y < 0 {
            self.byte(b'-');
        }
        self.num(y.unsigned_abs(), 4);
        self.byte(b'-');
        self.num(m as u64, 2);
        self.byte(b'-');
        self.num(d as u64, 2);
    }

    fn time(&mut self, secs_of_day: u32, nanos: u32, scale: u8) {
        self.num((secs_of_day / 3600) as u64, 2);
        self.byte(b':');
        self.num((secs_of_day / 60 % 60) as u64, 2);
        self.byte(b':');
        self.num((secs_of_day % 60) as u64, 2);
        if scale > 0 {
            self.byte(b'.');
            let digits = nanos / 10u32.pow(9 - scale as u32);
            self.num(digits as u64, scale as usize);
        }
    }

    fn datetime(&mut self, secs: i64, nanos: u32, scale: u8) {
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as u32;
        self.date(days);
        self.byte(b' ');
        self.time(sod, nanos, scale);
    }

    fn offset(&mut self, minutes: i64) {
        self.byte(if minutes < 0 { b'-' } else { b'+' });
        let m = minutes.unsigned_abs();
        self.num(m / 60, 2);
        self.byte(b':');
        self.num(m % 60, 2);
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }
}

/// `"18262"` → `2020-01-01`.
pub fn fmt_date<'b>(s: &str, buf: &'b mut Buf) -> Option<&'b str> {
    let days: i64 = s.trim().parse().ok()?;
    buf.clear();
    buf.date(days);
    Some(buf.as_str())
}

/// `"43200.123000000"` → `12:00:00.123` (scale 3).
pub fn fmt_time<'b>(s: &str, scale: u8, buf: &'b mut Buf) -> Option<&'b str> {
    let (secs, nanos) = parse_epoch(s)?;
    buf.clear();
    buf.time(secs.rem_euclid(86_400) as u32, nanos, scale);
    Some(buf.as_str())
}

/// Seconds since the epoch → `YYYY-MM-DD HH:MM:SS[.f]`, with `Z` for LTZ.
pub fn fmt_timestamp<'b>(s: &str, scale: u8, utc_suffix: bool, buf: &'b mut Buf) -> Option<&'b str> {
    let (secs, nanos) = parse_epoch(s)?;
    buf.clear();
    buf.datetime(secs, nanos, scale);
    if utc_suffix {
        buf.byte(b'Z');
    }
    Some(buf.as_str())
}

/// `"1616173619.000000000 960"` (UTC seconds, then the offset in minutes plus 1440) → local time and offset.
pub fn fmt_timestamp_tz<'b>(s: &str, scale: u8, buf: &'b mut Buf) -> Option<&'b str> {
    let s = s.trim();
    let (ts, off) = match s.rfind(' ') {
        Some(i) => (&s[..i], s[i + 1..].trim().parse::<i64>().ok()? - 1440),
        None => (s, 0),
    };
    let (secs, nanos) = parse_epoch(ts)?;
    buf.clear();
    buf.datetime(secs + off * 60, nanos, scale);
    buf.byte(b' ');
    buf.offset(off);
    Some(buf.as_str())
}

pub fn hex_decode_into(s: &str, out: &mut Vec<u8>) -> bool {
    out.clear();
    let b = s.as_bytes();
    let (pairs, rest) = b.as_chunks::<2>();
    if !rest.is_empty() {
        return false;
    }
    out.reserve(pairs.len());
    for [hi, lo] in pairs {
        let (Some(h), Some(l)) = (hex_val(*hi), hex_val(*lo)) else { return false };
        out.push(h << 4 | l);
    }
    true
}

#[inline]
fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Scratch space reused across cells.
#[derive(Default)]
pub struct Scratch {
    pub buf: Buf,
    pub bytes: Vec<u8>,
}

/// Pushes one non-null value.
#[inline]
pub fn push(col: &mut ColumnBuilder, conv: Conv, s: &str, scratch: &mut Scratch) {
    match conv {
        Conv::Text => col.push_str(s),
        Conv::Int => match s.parse::<i64>() {
            Ok(v) => col.push_i64(v),
            // NUMBER(38,0) holds more than an i64: keep the exact text.
            Err(_) => col.push_str(s),
        },
        Conv::Real => match s.parse::<f64>() {
            Ok(v) => col.push_f64(v),
            Err(_) => col.push_str(s),
        },
        Conv::Bool => match s {
            "true" | "TRUE" | "1" => col.push_bool(true),
            "false" | "FALSE" | "0" => col.push_bool(false),
            other => col.push_str(other),
        },
        Conv::Date => match fmt_date(s, &mut scratch.buf) {
            Some(t) => col.push_str(t),
            None => col.push_str(s),
        },
        Conv::Time(scale) => match fmt_time(s, scale, &mut scratch.buf) {
            Some(t) => col.push_str(t),
            None => col.push_str(s),
        },
        Conv::TsNtz(scale) => match fmt_timestamp(s, scale, false, &mut scratch.buf) {
            Some(t) => col.push_str(t),
            None => col.push_str(s),
        },
        Conv::TsLtz(scale) => match fmt_timestamp(s, scale, true, &mut scratch.buf) {
            Some(t) => col.push_str(t),
            None => col.push_str(s),
        },
        Conv::TsTz(scale) => match fmt_timestamp_tz(s, scale, &mut scratch.buf) {
            Some(t) => col.push_str(t),
            None => col.push_str(s),
        },
        Conv::Binary => {
            if hex_decode_into(s, &mut scratch.bytes) {
                col.push_bytes(&scratch.bytes);
            } else {
                col.push_str(s);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Streaming deserialization
// ---------------------------------------------------------------------------------------------------------

/// State shared by the seeds while a result is written.
pub struct Sink<'w> {
    pub w: &'w mut RowWriter,
    pub conv: &'w [Conv],
    pub scratch: Scratch,
    /// The writer refused more rows (limit or cancel).
    pub stopped: bool,
    /// Rows read past the point where the writer stopped.
    pub skipped: u64,
}

impl<'w> Sink<'w> {
    pub fn new(w: &'w mut RowWriter, conv: &'w [Conv]) -> Self {
        Sink { w, conv, scratch: Scratch::default(), stopped: false, skipped: 0 }
    }

    /// Writes the rows of a `data` array.
    pub fn write_rows(&mut self, json: &str) -> serde_json::Result<()> {
        let mut de = serde_json::Deserializer::from_str(json);
        RowsSeed(self).deserialize(&mut de)?;
        de.end()
    }

    /// Writes a partition response: an object with `data`, or a bare array of rows.
    pub fn write_partition(&mut self, body: &[u8]) -> serde_json::Result<()> {
        let mut de = serde_json::Deserializer::from_slice(body);
        PartitionSeed(self).deserialize(&mut de)?;
        de.end()
    }
}

struct RowsSeed<'a, 'w>(&'a mut Sink<'w>);

impl<'de> DeserializeSeed<'de> for RowsSeed<'_, '_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for RowsSeed<'_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of rows")
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let sink = self.0;
        loop {
            if sink.stopped {
                match seq.next_element::<IgnoredAny>()? {
                    Some(_) => sink.skipped += 1,
                    None => break,
                }
            } else if seq.next_element_seed(RowSeed(sink))?.is_none() {
                break;
            }
        }
        Ok(())
    }
}

struct RowSeed<'a, 'w>(&'a mut Sink<'w>);

impl<'de> DeserializeSeed<'de> for RowSeed<'_, '_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for RowSeed<'_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a row")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let sink = self.0;
        let mut i = 0;
        loop {
            if i < sink.conv.len() {
                if seq.next_element_seed(CellSeed { sink: &mut *sink, col: i })?.is_none() {
                    break;
                }
            } else if seq.next_element::<IgnoredAny>()?.is_none() {
                break;
            }
            i += 1;
        }
        if !sink.w.end_row() {
            sink.stopped = true;
        }
        Ok(())
    }
}

struct CellSeed<'a, 'w> {
    sink: &'a mut Sink<'w>,
    col: usize,
}

impl<'de> DeserializeSeed<'de> for CellSeed<'_, '_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl CellSeed<'_, '_> {
    #[inline]
    fn put(self, s: &str) {
        let conv = self.sink.conv[self.col];
        push(self.sink.w.col(self.col), conv, s, &mut self.sink.scratch);
    }
}

impl<'de> Visitor<'de> for CellSeed<'_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a string or null")
    }
    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<(), E> {
        self.put(v);
        Ok(())
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        self.put(v);
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.sink.w.col(self.col).push_null();
        Ok(())
    }
    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        self.visit_unit()
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<(), E> {
        self.sink.w.col(self.col).push_bool(v);
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<(), E> {
        self.sink.w.col(self.col).push_i64(v);
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<(), E> {
        self.sink.w.col(self.col).push_u64(v);
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<(), E> {
        self.sink.w.col(self.col).push_f64(v);
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        // Not produced by jsonv2; keep it as JSON text rather than failing.
        let mut items = Vec::new();
        while let Some(v) = seq.next_element::<serde_json::Value>()? {
            items.push(v);
        }
        self.put(&serde_json::Value::Array(items).to_string());
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut obj = serde_json::Map::new();
        while let Some((k, v)) = map.next_entry::<String, serde_json::Value>()? {
            obj.insert(k, v);
        }
        self.put(&serde_json::Value::Object(obj).to_string());
        Ok(())
    }
}

struct PartitionSeed<'a, 'w>(&'a mut Sink<'w>);

impl<'de> DeserializeSeed<'de> for PartitionSeed<'_, '_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for PartitionSeed<'_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a partition")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
        RowsSeed(self.0).visit_seq(seq)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let sink = self.0;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            if key == "data" {
                map.next_value_seed(RowsSeed(&mut *sink))?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag_core::{Cell, ExecContext, Run};
    use std::sync::Arc;

    fn rt(ty: &str, scale: Option<i64>) -> RowType {
        RowType { name: "c".into(), ty: ty.into(), scale, ..Default::default() }
    }

    fn conv(ty: &str, scale: Option<i64>, s: &str) -> String {
        let (_, c) = column(&rt(ty, scale));
        let mut b = sag_core::BatchBuilder::with_storage(&[sag_core::Storage::Auto]);
        let mut scratch = Scratch::default();
        push(b.col(0), c, s, &mut scratch);
        b.end_row();
        b.take().cell(0, 0).to_plain()
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(18_262), (2020, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(-719_162), (1, 1, 1));
        assert_eq!(civil_from_days(2_932_896), (9999, 12, 31));
    }

    #[test]
    fn epochs() {
        assert_eq!(parse_epoch("1.5"), Some((1, 500_000_000)));
        assert_eq!(parse_epoch("-1.5"), Some((-2, 500_000_000)));
        assert_eq!(parse_epoch("-0.000000001"), Some((-1, 999_999_999)));
        assert_eq!(parse_epoch("-3"), Some((-3, 0)));
        assert_eq!(parse_epoch("12.1234567891"), Some((12, 123_456_789)));
        assert_eq!(parse_epoch("x"), None);
        assert_eq!(parse_epoch(""), None);
    }

    #[test]
    fn converts_values() {
        assert_eq!(conv("fixed", Some(0), "42"), "42");
        assert_eq!(conv("fixed", Some(0), "-9223372036854775808"), "-9223372036854775808");
        assert_eq!(
            conv("fixed", Some(0), "99999999999999999999999999999999999999"),
            "99999999999999999999999999999999999999"
        );
        assert_eq!(conv("fixed", Some(2), "123.40"), "123.40");
        assert_eq!(conv("real", None, "1.5"), "1.5");
        assert_eq!(conv("real", None, "inf"), "Infinity");
        assert_eq!(conv("real", None, "-inf"), "-Infinity");
        assert_eq!(conv("real", None, "NaN"), "NaN");
        assert_eq!(conv("boolean", None, "true"), "true");
        assert_eq!(conv("boolean", None, "false"), "false");
        assert_eq!(conv("text", None, "héllo"), "héllo");
        assert_eq!(conv("date", None, "18262"), "2020-01-01");
        assert_eq!(conv("date", None, "-1"), "1969-12-31");
        assert_eq!(conv("time", Some(3), "43200.123000000"), "12:00:00.123");
        assert_eq!(conv("time", Some(0), "3661"), "01:01:01");
        assert_eq!(conv("time", Some(9), "86399.999999999"), "23:59:59.999999999");
        assert_eq!(conv("timestamp_ntz", Some(9), "1616173619.000000000"), "2021-03-19 17:06:59.000000000");
        assert_eq!(conv("timestamp_ntz", Some(3), "-1.500000000"), "1969-12-31 23:59:58.500");
        assert_eq!(conv("timestamp_ntz", Some(0), "0"), "1970-01-01 00:00:00");
        assert_eq!(conv("timestamp_ltz", Some(3), "1616173619.123000000"), "2021-03-19 17:06:59.123Z");
        // +01:00 (60 + 1440).
        assert_eq!(conv("timestamp_tz", Some(3), "1616173619.123000000 1500"), "2021-03-19 18:06:59.123 +01:00");
        // -08:00 (−480 + 1440 = 960).
        assert_eq!(conv("timestamp_tz", Some(0), "1616173619.000000000 960"), "2021-03-19 09:06:59 -08:00");
        // +05:30 crossing midnight.
        assert_eq!(conv("timestamp_tz", Some(0), "1616178480 1770"), "2021-03-19 23:58:00 +05:30");
        assert_eq!(conv("timestamp_tz", Some(0), "1616180400 1770"), "2021-03-20 00:30:00 +05:30");
        assert_eq!(conv("binary", None, "DEADbeef"), "\\xdeadbeef");
        assert_eq!(conv("binary", None, "xyz"), "xyz");
        assert_eq!(conv("variant", None, "{\n  \"a\": 1\n}"), "{\n  \"a\": 1\n}");
    }

    #[test]
    fn column_kinds() {
        assert_eq!(column(&rt("fixed", Some(0))).0.kind, ValueKind::Int);
        assert_eq!(column(&rt("fixed", Some(2))).0.kind, ValueKind::Decimal);
        assert_eq!(column(&rt("fixed", Some(2))).0.type_name, "NUMBER(38,2)");
        assert_eq!(column(&rt("object", None)).0.kind, ValueKind::Json);
        assert_eq!(column(&rt("timestamp_tz", Some(3))).0.type_name, "TIMESTAMP_TZ(3)");
        assert_eq!(column(&rt("vector", None)).0.kind, ValueKind::Other);
    }

    #[test]
    fn streams_rows_with_limit() {
        let run = Arc::new(Run::default());
        let mut ctx = ExecContext::new(run, "q");
        ctx.max_rows = Some(2);
        let cols = [rt("fixed", Some(0)), rt("text", None), rt("date", None)];
        let (metas, convs): (Vec<_>, Vec<_>) = cols.iter().map(column).unzip();
        let mut w = ctx.rows(metas);
        let rs = w.result().clone();
        let mut sink = Sink::new(&mut w, &convs);
        sink.write_rows(r#"[["1","a\"b","0"],["2",null,"1"],["3","c","2"]]"#).unwrap();
        assert!(sink.stopped);
        assert_eq!(sink.skipped, 1);
        // A later partition is skipped entirely.
        sink.write_partition(br#"{"data":[["4","d","3"]],"other":1}"#).unwrap();
        assert_eq!(sink.skipped, 2);
        w.finish(true);
        let snap = rs.snapshot();
        assert_eq!(snap.rows, 2);
        assert_eq!(snap.cell(0, 1), Cell::Text("a\"b"));
        assert_eq!(snap.cell(1, 1), Cell::Null);
        assert_eq!(snap.cell(1, 2), Cell::Text("1970-01-02"));
        assert!(rs.status().truncated);
    }

    #[test]
    fn partitions_as_object_or_array() {
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run, "q");
        let (metas, convs): (Vec<_>, Vec<_>) = [rt("fixed", Some(0))].iter().map(column).unzip();
        let mut w = ctx.rows(metas);
        let rs = w.result().clone();
        let mut sink = Sink::new(&mut w, &convs);
        sink.write_partition(br#"[["1"],["2"]]"#).unwrap();
        sink.write_partition(br#"{"data":[["3"]]}"#).unwrap();
        sink.write_partition(br#"{"code":"x"}"#).unwrap();
        assert!(sink.write_partition(b"[[").is_err());
        drop(sink);
        w.finish(false);
        assert_eq!(rs.snapshot().rows, 3);
        assert_eq!(rs.snapshot().cell(2, 0), Cell::Int(3));
    }
}
