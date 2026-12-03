//! Arrow record batches from DuckDB into the app's columnar result store.
//!
//! Each column is downcast once per batch to a typed [`Reader`]; the hot loop then only matches an enum
//! and copies a primitive or a `&str` into the column builder. Types the grid stores as text (decimals,
//! temporals, nested values) are formatted with DuckDB's own text rules into one reused buffer.

use std::fmt::Write;
use std::str::FromStr;

use chrono::{Offset, TimeZone};
use duckdb::arrow::array::{
    Array, ArrayRef, AsArray, BinaryArray, BinaryViewArray, BooleanArray, Decimal256Array, DictionaryArray,
    FixedSizeBinaryArray, GenericListArray, LargeBinaryArray, LargeStringArray, MapArray, OffsetSizeTrait, StringArray,
    StringViewArray, StructArray, UnionArray,
};
use duckdb::arrow::buffer::NullBuffer;
use duckdb::arrow::datatypes::*;
use duckdb::arrow::util::display::{ArrayFormatter, FormatOptions};
use duckdb::ffi;
use sag_core::{ColumnBuilder, RowWriter};

use crate::fmt;

/// How a DuckDB type needs reading beyond what its Arrow type says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Special {
    None,
    /// HUGEINT arrives as Decimal128(38, 0): native when it fits in i64.
    Huge,
    /// UHUGEINT arrives as Decimal128(38, 0) holding the u128 bits.
    UHuge,
    /// TIME WITH TIME ZONE loses its offset in Arrow: read DuckDB's vector directly.
    TimeTz,
    /// BIT arrives as DuckDB's binary encoding.
    Bit,
    /// BIGNUM arrives as DuckDB's binary encoding.
    Bignum,
}

/// Where a time zone's offset comes from.
#[derive(Debug, Clone, Copy)]
enum Tz {
    Fixed(i32),
    Named(chrono_tz::Tz),
}

impl Tz {
    fn parse(s: &str) -> Option<Tz> {
        let t = s.trim();
        if matches!(t.to_ascii_uppercase().as_str(), "UTC" | "Z" | "GMT" | "ETC/UTC" | "ETC/GMT" | "+00:00" | "+00") {
            return Some(Tz::Fixed(0));
        }
        if let Some(rest) = t.strip_prefix('+').map(|r| (1, r)).or_else(|| t.strip_prefix('-').map(|r| (-1, r))) {
            let (sign, r) = rest;
            let digits: String = r.chars().filter(|c| c.is_ascii_digit()).collect();
            let (h, m) = match digits.len() {
                1 | 2 => (digits.parse::<i32>().ok()?, 0),
                4 => (digits[..2].parse::<i32>().ok()?, digits[2..].parse::<i32>().ok()?),
                _ => return None,
            };
            return Some(Tz::Fixed(sign * (h * 3600 + m * 60)));
        }
        chrono_tz::Tz::from_str(t).ok().map(Tz::Named)
    }

    /// Seconds east of UTC at the instant `secs` since the epoch.
    #[inline]
    fn offset_at(&self, secs: i64) -> i32 {
        match self {
            Tz::Fixed(o) => *o,
            Tz::Named(tz) => match chrono::DateTime::from_timestamp(secs, 0) {
                Some(dt) => tz.offset_from_utc_datetime(&dt.naive_utc()).fix().local_minus_utc(),
                None => 0,
            },
        }
    }
}

fn units_per_sec(unit: &TimeUnit) -> i64 {
    match unit {
        TimeUnit::Second => 1,
        TimeUnit::Millisecond => 1_000,
        TimeUnit::Microsecond => 1_000_000,
        TimeUnit::Nanosecond => 1_000_000_000,
    }
}

/// One column of one batch, downcast for the hot loop.
enum Reader<'a> {
    Null,
    I8(&'a [i8]),
    I16(&'a [i16]),
    I32(&'a [i32]),
    I64(&'a [i64]),
    U8(&'a [u8]),
    U16(&'a [u16]),
    U32(&'a [u32]),
    U64(&'a [u64]),
    F32(&'a [f32]),
    F64(&'a [f64]),
    Bool(&'a BooleanArray),
    Str(&'a StringArray),
    LargeStr(&'a LargeStringArray),
    StrView(&'a StringViewArray),
    Bin(&'a BinaryArray),
    LargeBin(&'a LargeBinaryArray),
    BinView(&'a BinaryViewArray),
    FixedBin(&'a FixedSizeBinaryArray),
    Bit(&'a BinaryArray),
    Bignum(&'a BinaryArray),
    Dict8(&'a [u8], &'a StringArray),
    Dict16(&'a [u16], &'a StringArray),
    Dict32(&'a [u32], &'a StringArray),
    Date32(&'a [i32]),
    Ts(&'a [i64], i64),
    TsTz(&'a [i64], i64, Tz),
    Time64(&'a [i64], i64),
    Time32(&'a [i32], i64),
    TimeTz(*const u64),
    IntervalMdn(&'a [IntervalMonthDayNano]),
    IntervalDt(&'a [IntervalDayTime]),
    IntervalYm(&'a [i32]),
    Dec32(&'a [i32], u32),
    Dec64(&'a [i64], u32),
    Dec128(&'a [i128], u32),
    Huge(&'a [i128]),
    UHuge(&'a [i128]),
    Dec256(&'a Decimal256Array),
    Nested(&'a dyn Array),
    Fmt(ArrayFormatter<'a>),
}

/// Formatting options for types we leave to Arrow (durations and anything new).
fn fallback_options() -> FormatOptions<'static> {
    FormatOptions::new().with_null("NULL").with_display_error(true)
}

fn reader<'a>(arr: &'a ArrayRef, special: Special, chunk_vec: Option<*const u64>) -> Reader<'a> {
    use DataType as D;
    if special == Special::TimeTz
        && let Some(p) = chunk_vec
    {
        return Reader::TimeTz(p);
    }
    match arr.data_type() {
        D::Null => Reader::Null,
        D::Int8 => Reader::I8(arr.as_primitive::<Int8Type>().values()),
        D::Int16 => Reader::I16(arr.as_primitive::<Int16Type>().values()),
        D::Int32 => Reader::I32(arr.as_primitive::<Int32Type>().values()),
        D::Int64 => Reader::I64(arr.as_primitive::<Int64Type>().values()),
        D::UInt8 => Reader::U8(arr.as_primitive::<UInt8Type>().values()),
        D::UInt16 => Reader::U16(arr.as_primitive::<UInt16Type>().values()),
        D::UInt32 => Reader::U32(arr.as_primitive::<UInt32Type>().values()),
        D::UInt64 => Reader::U64(arr.as_primitive::<UInt64Type>().values()),
        D::Float32 => Reader::F32(arr.as_primitive::<Float32Type>().values()),
        D::Float64 => Reader::F64(arr.as_primitive::<Float64Type>().values()),
        D::Boolean => Reader::Bool(arr.as_boolean()),
        D::Utf8 => Reader::Str(arr.as_string::<i32>()),
        D::LargeUtf8 => Reader::LargeStr(arr.as_string::<i64>()),
        D::Utf8View => Reader::StrView(arr.as_string_view()),
        D::Binary => match special {
            Special::Bit => Reader::Bit(arr.as_binary::<i32>()),
            Special::Bignum => Reader::Bignum(arr.as_binary::<i32>()),
            _ => Reader::Bin(arr.as_binary::<i32>()),
        },
        D::LargeBinary => Reader::LargeBin(arr.as_binary::<i64>()),
        D::BinaryView => Reader::BinView(arr.as_binary_view()),
        D::FixedSizeBinary(_) => Reader::FixedBin(arr.as_fixed_size_binary()),
        D::Dictionary(k, v) if matches!(v.as_ref(), D::Utf8) => match k.as_ref() {
            D::UInt8 => {
                let d = arr.as_dictionary::<UInt8Type>();
                Reader::Dict8(d.keys().values(), d.values().as_string::<i32>())
            }
            D::UInt16 => {
                let d = arr.as_dictionary::<UInt16Type>();
                Reader::Dict16(d.keys().values(), d.values().as_string::<i32>())
            }
            D::UInt32 => {
                let d = arr.as_dictionary::<UInt32Type>();
                Reader::Dict32(d.keys().values(), d.values().as_string::<i32>())
            }
            _ => Reader::Nested(arr.as_ref()),
        },
        D::Date32 => Reader::Date32(arr.as_primitive::<Date32Type>().values()),
        D::Timestamp(unit, tz) => {
            let values: &[i64] = match unit {
                TimeUnit::Second => arr.as_primitive::<TimestampSecondType>().values(),
                TimeUnit::Millisecond => arr.as_primitive::<TimestampMillisecondType>().values(),
                TimeUnit::Microsecond => arr.as_primitive::<TimestampMicrosecondType>().values(),
                TimeUnit::Nanosecond => arr.as_primitive::<TimestampNanosecondType>().values(),
            };
            let ups = units_per_sec(unit);
            match tz {
                None => Reader::Ts(values, ups),
                Some(name) => match Tz::parse(name) {
                    Some(tz) => Reader::TsTz(values, ups, tz),
                    None => fallback(arr),
                },
            }
        }
        D::Time64(unit) => {
            let values: &[i64] = match unit {
                TimeUnit::Nanosecond => arr.as_primitive::<Time64NanosecondType>().values(),
                _ => arr.as_primitive::<Time64MicrosecondType>().values(),
            };
            Reader::Time64(values, units_per_sec(unit))
        }
        D::Time32(unit) => {
            let values: &[i32] = match unit {
                TimeUnit::Second => arr.as_primitive::<Time32SecondType>().values(),
                _ => arr.as_primitive::<Time32MillisecondType>().values(),
            };
            Reader::Time32(values, units_per_sec(unit))
        }
        D::Interval(IntervalUnit::MonthDayNano) => {
            Reader::IntervalMdn(arr.as_primitive::<IntervalMonthDayNanoType>().values())
        }
        D::Interval(IntervalUnit::DayTime) => Reader::IntervalDt(arr.as_primitive::<IntervalDayTimeType>().values()),
        D::Interval(IntervalUnit::YearMonth) => {
            Reader::IntervalYm(arr.as_primitive::<IntervalYearMonthType>().values())
        }
        D::Decimal32(_, s) => Reader::Dec32(arr.as_primitive::<Decimal32Type>().values(), (*s).max(0) as u32),
        D::Decimal64(_, s) => Reader::Dec64(arr.as_primitive::<Decimal64Type>().values(), (*s).max(0) as u32),
        D::Decimal128(_, s) => {
            let values = arr.as_primitive::<Decimal128Type>().values();
            match special {
                Special::Huge => Reader::Huge(values),
                Special::UHuge => Reader::UHuge(values),
                _ => Reader::Dec128(values, (*s).max(0) as u32),
            }
        }
        D::Decimal256(_, _) => Reader::Dec256(arr.as_primitive::<Decimal256Type>()),
        D::List(_)
        | D::LargeList(_)
        | D::FixedSizeList(_, _)
        | D::Struct(_)
        | D::Map(_, _)
        | D::Union(_, _)
        | D::Dictionary(_, _) => Reader::Nested(arr.as_ref()),
        _ => fallback(arr),
    }
}

/// Arrow's own display for types without a DuckDB-specific form (durations, anything new).
fn fallback(arr: &ArrayRef) -> Reader<'_> {
    match ArrayFormatter::try_new(arr.as_ref(), &fallback_options()) {
        Ok(f) => Reader::Fmt(f),
        Err(_) => Reader::Nested(arr.as_ref()),
    }
}

impl Reader<'_> {
    /// Writes value `i` (known to be non-null) into `b`.
    #[inline]
    fn push(&self, i: usize, b: &mut ColumnBuilder, s: &mut String, s2: &mut String) {
        match self {
            Reader::Null => b.push_null(),
            Reader::I8(v) => b.push_i64(v[i] as i64),
            Reader::I16(v) => b.push_i64(v[i] as i64),
            Reader::I32(v) => b.push_i64(v[i] as i64),
            Reader::I64(v) => b.push_i64(v[i]),
            Reader::U8(v) => b.push_u64(v[i] as u64),
            Reader::U16(v) => b.push_u64(v[i] as u64),
            Reader::U32(v) => b.push_u64(v[i] as u64),
            Reader::U64(v) => b.push_u64(v[i]),
            Reader::F32(v) => b.push_f64(fmt::f32_as_f64(v[i], s)),
            Reader::F64(v) => b.push_f64(v[i]),
            Reader::Bool(a) => b.push_bool(a.value(i)),
            Reader::Str(a) => b.push_str(a.value(i)),
            Reader::LargeStr(a) => b.push_str(a.value(i)),
            Reader::StrView(a) => b.push_str(a.value(i)),
            Reader::Bin(a) => b.push_bytes(a.value(i)),
            Reader::LargeBin(a) => b.push_bytes(a.value(i)),
            Reader::BinView(a) => b.push_bytes(a.value(i)),
            Reader::FixedBin(a) => b.push_bytes(a.value(i)),
            Reader::Dict8(k, v) => b.push_str(v.value(k[i] as usize)),
            Reader::Dict16(k, v) => b.push_str(v.value(k[i] as usize)),
            Reader::Dict32(k, v) => b.push_str(v.value(k[i] as usize)),
            Reader::Huge(v) => {
                let x = v[i];
                if let Ok(small) = i64::try_from(x) {
                    b.push_i64(small);
                } else {
                    s.clear();
                    fmt::decimal_i128(s, x, 0);
                    b.push_str(s);
                }
            }
            Reader::UHuge(v) => {
                let x = v[i] as u128;
                if let Ok(small) = u64::try_from(x) {
                    b.push_u64(small);
                } else {
                    s.clear();
                    fmt::u128_text(s, x);
                    b.push_str(s);
                }
            }
            other => {
                s.clear();
                other.write_text(i, s, s2);
                b.push_str(s);
            }
        }
    }

    /// Text of value `i` for readers stored as text.
    fn write_text(&self, i: usize, s: &mut String, s2: &mut String) {
        match self {
            Reader::Bit(a) => fmt::bits(s, a.value(i)),
            Reader::Bignum(a) => fmt::bignum(s, a.value(i)),
            Reader::Date32(v) => fmt::date(s, v[i]),
            Reader::Ts(v, ups) => fmt::timestamp(s, v[i], *ups),
            Reader::TsTz(v, ups, tz) => timestamp_tz(s, v[i], *ups, tz),
            Reader::Time64(v, ups) => fmt::time_of_day(s, v[i], *ups),
            Reader::Time32(v, ups) => fmt::time_of_day(s, v[i] as i64, *ups),
            Reader::TimeTz(p) => {
                // SAFETY: `p` points at the chunk's TIME_TZ data, which outlives this batch, and `i` is
                // within the chunk's size.
                let bits = unsafe { *p.add(i) };
                time_tz(s, bits);
            }
            Reader::IntervalMdn(v) => {
                let x = v[i];
                fmt::interval(s, x.months, x.days, x.nanoseconds / 1_000);
            }
            Reader::IntervalDt(v) => {
                let x = v[i];
                fmt::interval(s, 0, x.days, x.milliseconds as i64 * 1_000);
            }
            Reader::IntervalYm(v) => fmt::interval(s, v[i], 0, 0),
            Reader::Dec32(v, sc) => fmt::decimal_i128(s, v[i] as i128, *sc),
            Reader::Dec64(v, sc) => fmt::decimal_i128(s, v[i] as i128, *sc),
            Reader::Dec128(v, sc) => fmt::decimal_i128(s, v[i], *sc),
            Reader::Dec256(a) => {
                let _ = write!(s, "{}", a.value_as_string(i));
            }
            Reader::Nested(a) => nested(*a, i, s, s2),
            Reader::Fmt(f) => {
                let _ = write!(s, "{}", f.value(i));
            }
            // Natively stored readers never get here; keep a readable fallback anyway.
            _ => s.push('?'),
        }
    }
}

fn timestamp_tz(s: &mut String, v: i64, ups: i64, tz: &Tz) {
    if v == i64::MAX || v == -i64::MAX {
        fmt::timestamp(s, v, ups);
        return;
    }
    let off = tz.offset_at(v.div_euclid(ups));
    fmt::timestamp(s, v.saturating_add(off as i64 * ups), ups);
    fmt::offset(s, off);
}

fn time_tz(s: &mut String, bits: u64) {
    // SAFETY: plain conversion of a value type.
    let t = unsafe { ffi::duckdb_from_time_tz(ffi::duckdb_time_tz { bits }) };
    let tod = ((t.time.hour as i64 * 60 + t.time.min as i64) * 60 + t.time.sec as i64) * fmt::MICROS_PER_SEC
        + t.time.micros as i64;
    fmt::time_of_day(s, tod, fmt::MICROS_PER_SEC);
    fmt::offset(s, t.offset);
}

/// Text inside a nested value: quoted when DuckDB would quote it.
fn nested_str(out: &mut String, v: &str, struct_key: bool) {
    let b = v.as_bytes();
    let needs = struct_key
        || b.is_empty()
        || b[0].is_ascii_whitespace()
        || (b.len() >= 2 && b[b.len() - 1].is_ascii_whitespace())
        || v.eq_ignore_ascii_case("null")
        || b.iter()
            .any(|c| matches!(c, b'"' | b'\'' | b'(' | b')' | b',' | b':' | b'=' | b'[' | b'\\' | b']' | b'{' | b'}'));
    if !needs {
        out.push_str(v);
        return;
    }
    out.push('\'');
    for ch in v.chars() {
        if ch == '\'' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('\'');
}

fn list_items<O: OffsetSizeTrait>(a: &GenericListArray<O>, i: usize, out: &mut String, s2: &mut String) {
    let offs = a.value_offsets();
    let (start, end) = (offs[i].as_usize(), offs[i + 1].as_usize());
    let values = a.values();
    out.push('[');
    for j in start..end {
        if j > start {
            out.push_str(", ");
        }
        nested(values.as_ref(), j, out, s2);
    }
    out.push(']');
}

/// A value of any type inside (or as) a nested value, in DuckDB's text form.
pub(crate) fn nested(arr: &dyn Array, i: usize, out: &mut String, s2: &mut String) {
    use DataType as D;
    if arr.is_null(i) {
        out.push_str("NULL");
        return;
    }
    match arr.data_type() {
        D::Null => out.push_str("NULL"),
        D::Boolean => out.push_str(if arr.as_boolean().value(i) { "true" } else { "false" }),
        D::Int8 => push_int(out, arr.as_primitive::<Int8Type>().value(i) as i64),
        D::Int16 => push_int(out, arr.as_primitive::<Int16Type>().value(i) as i64),
        D::Int32 => push_int(out, arr.as_primitive::<Int32Type>().value(i) as i64),
        D::Int64 => push_int(out, arr.as_primitive::<Int64Type>().value(i)),
        D::UInt8 => push_int(out, arr.as_primitive::<UInt8Type>().value(i) as i64),
        D::UInt16 => push_int(out, arr.as_primitive::<UInt16Type>().value(i) as i64),
        D::UInt32 => push_int(out, arr.as_primitive::<UInt32Type>().value(i) as i64),
        D::UInt64 => {
            let _ = write!(out, "{}", arr.as_primitive::<UInt64Type>().value(i));
        }
        D::Float32 => {
            let v = fmt::f32_as_f64(arr.as_primitive::<Float32Type>().value(i), s2);
            out.push_str(&sag_core::format::float_to_string(v));
        }
        D::Float64 => out.push_str(&sag_core::format::float_to_string(arr.as_primitive::<Float64Type>().value(i))),
        D::Utf8 => nested_str(out, arr.as_string::<i32>().value(i), false),
        D::LargeUtf8 => nested_str(out, arr.as_string::<i64>().value(i), false),
        D::Utf8View => nested_str(out, arr.as_string_view().value(i), false),
        D::Binary => fmt::blob(out, arr.as_binary::<i32>().value(i)),
        D::LargeBinary => fmt::blob(out, arr.as_binary::<i64>().value(i)),
        D::BinaryView => fmt::blob(out, arr.as_binary_view().value(i)),
        D::FixedSizeBinary(_) => fmt::blob(out, arr.as_fixed_size_binary().value(i)),
        D::List(_) => list_items(arr.as_list::<i32>(), i, out, s2),
        D::LargeList(_) => list_items(arr.as_list::<i64>(), i, out, s2),
        D::FixedSizeList(_, n) => {
            let a = arr.as_fixed_size_list();
            let n = *n as usize;
            let values = a.values();
            let start = a.value_offset_at(i);
            out.push('[');
            for j in 0..n {
                if j > 0 {
                    out.push_str(", ");
                }
                nested(values.as_ref(), start + j, out, s2);
            }
            out.push(']');
        }
        D::Struct(fields) => {
            let a: &StructArray = arr.as_struct();
            out.push('{');
            for (k, f) in fields.iter().enumerate() {
                if k > 0 {
                    out.push_str(", ");
                }
                nested_str(out, f.name(), true);
                out.push_str(": ");
                nested(a.column(k).as_ref(), i, out, s2);
            }
            out.push('}');
        }
        D::Map(_, _) => {
            let a: &MapArray = arr.as_map();
            let offs = a.value_offsets();
            let (start, end) = (offs[i] as usize, offs[i + 1] as usize);
            let (keys, values) = (a.keys(), a.values());
            out.push('{');
            for j in start..end {
                if j > start {
                    out.push_str(", ");
                }
                nested(keys.as_ref(), j, out, s2);
                out.push('=');
                nested(values.as_ref(), j, out, s2);
            }
            out.push('}');
        }
        D::Union(_, _) => {
            let a: &UnionArray = arr.as_union();
            let tid = a.type_id(i);
            let child = a.child(tid);
            nested(child.as_ref(), a.value_offset(i), out, s2);
        }
        D::Dictionary(k, _) => {
            let key = match k.as_ref() {
                D::UInt8 => arr.as_dictionary::<UInt8Type>().keys().value(i) as usize,
                D::UInt16 => arr.as_dictionary::<UInt16Type>().keys().value(i) as usize,
                D::UInt32 => arr.as_dictionary::<UInt32Type>().keys().value(i) as usize,
                D::Int8 => arr.as_dictionary::<Int8Type>().keys().value(i) as usize,
                D::Int16 => arr.as_dictionary::<Int16Type>().keys().value(i) as usize,
                D::Int32 => arr.as_dictionary::<Int32Type>().keys().value(i) as usize,
                D::Int64 => arr.as_dictionary::<Int64Type>().keys().value(i) as usize,
                _ => {
                    fallback_value(arr, i, out);
                    return;
                }
            };
            let values = dictionary_values(arr);
            nested(values.as_ref(), key, out, s2);
        }
        _ => {
            // Scalars with a DuckDB text form (temporal, decimal...): reuse the top-level readers.
            let owned: ArrayRef = arr.slice(i, 1);
            let r = reader(&owned, Special::None, None);
            match r {
                Reader::Fmt(_) | Reader::Nested(_) => fallback_value(arr, i, out),
                r => {
                    let mut tmp = String::new();
                    r.write_text(0, &mut tmp, s2);
                    out.push_str(&tmp);
                }
            }
        }
    }
}

fn dictionary_values(arr: &dyn Array) -> ArrayRef {
    macro_rules! values {
        ($($t:ty),*) => {
            $(if let Some(d) = arr.as_any().downcast_ref::<DictionaryArray<$t>>() {
                return d.values().clone();
            })*
        };
    }
    values!(UInt8Type, UInt16Type, UInt32Type, UInt64Type, Int8Type, Int16Type, Int32Type, Int64Type);
    std::sync::Arc::new(duckdb::arrow::array::NullArray::new(arr.len()))
}

fn fallback_value(arr: &dyn Array, i: usize, out: &mut String) {
    match ArrayFormatter::try_new(arr, &fallback_options()) {
        Ok(f) => {
            let _ = write!(out, "{}", f.value(i));
        }
        Err(_) => out.push('?'),
    }
}

#[inline]
fn push_int(out: &mut String, v: i64) {
    let _ = write!(out, "{v}");
}

/// What [`Converter::write`] did with a batch.
pub(crate) enum Written {
    /// Every row went in; keep reading.
    All,
    /// The writer stopped (row limit or cancel) before the end; `rest` says rows of this batch were left.
    Stopped { rest: bool },
}

/// Converts the batches of one result.
pub(crate) struct Converter {
    specials: Vec<Special>,
    s: String,
    s2: String,
}

impl Converter {
    pub(crate) fn new(specials: Vec<Special>) -> Self {
        Converter { specials, s: String::with_capacity(64), s2: String::new() }
    }

    /// Whether `chunk` vectors are needed for raw reads.
    pub(crate) fn needs_chunk(&self) -> bool {
        self.specials.contains(&Special::TimeTz)
    }

    /// Writes the rows of `batch` into `w`. `raw[i]` is the DuckDB vector data of column `i` where a raw
    /// read is needed.
    pub(crate) fn write(&mut self, batch: &StructArray, raw: &[Option<*const u64>], w: &mut RowWriter) -> Written {
        let cols = batch.columns();
        let readers: Vec<Reader<'_>> = cols
            .iter()
            .enumerate()
            .map(|(c, a)| {
                reader(a, self.specials.get(c).copied().unwrap_or(Special::None), raw.get(c).copied().flatten())
            })
            .collect();
        // Logical nulls: unions have no null buffer of their own. TIME_TZ raw columns use the Arrow validity,
        // which DuckDB fills from the same vector.
        let nulls: Vec<Option<NullBuffer>> = cols.iter().map(|a| a.logical_nulls()).collect();
        let len = batch.len();
        let (s, s2) = (&mut self.s, &mut self.s2);
        for r in 0..len {
            for (c, rd) in readers.iter().enumerate() {
                let b = w.col(c);
                if let Some(n) = &nulls[c]
                    && n.is_null(r)
                {
                    b.push_null();
                    continue;
                }
                rd.push(r, b, s, s2);
            }
            if !w.end_row() {
                return Written::Stopped { rest: r + 1 < len };
            }
        }
        Written::All
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::arrow::array::{Int32Array, ListArray, StringArray};
    use std::sync::Arc;

    #[test]
    fn nested_lists_and_strings() {
        let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![Some(vec![Some(1), None, Some(3)])]);
        let mut out = String::new();
        nested(&list, 0, &mut out, &mut String::new());
        assert_eq!(out, "[1, NULL, 3]");

        let strs = StringArray::from(vec!["a", "b c", "x,y", "", "null"]);
        let mut out = String::new();
        for i in 0..strs.len() {
            if i > 0 {
                out.push(' ');
            }
            nested(&strs, i, &mut out, &mut String::new());
        }
        assert_eq!(out, "a b c 'x,y' '' 'null'");
    }

    #[test]
    fn nested_struct() {
        let a: ArrayRef = Arc::new(Int32Array::from(vec![1]));
        let b: ArrayRef = Arc::new(StringArray::from(vec!["x"]));
        let s = StructArray::try_from(vec![("a", a), ("b", b)]).unwrap();
        let mut out = String::new();
        nested(&s, 0, &mut out, &mut String::new());
        assert_eq!(out, "{'a': 1, 'b': x}");
    }

    #[test]
    fn time_zones_parse() {
        assert!(matches!(Tz::parse("UTC"), Some(Tz::Fixed(0))));
        assert!(matches!(Tz::parse("+05:30"), Some(Tz::Fixed(19_800))));
        assert!(matches!(Tz::parse("-03"), Some(Tz::Fixed(-10_800))));
        let ny = Tz::parse("America/New_York").unwrap();
        // 2024-01-02 03:04:05 UTC is 22:04:05 the day before in New York (UTC-5).
        assert_eq!(ny.offset_at(1_704_164_645), -5 * 3600);
        let mut s = String::new();
        timestamp_tz(&mut s, 1_704_164_645_120_000, 1_000_000, &ny);
        assert_eq!(s, "2024-01-01 22:04:05.12-05");
    }
}
