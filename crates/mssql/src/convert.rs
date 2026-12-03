//! TDS values → grid cells. Integers, floats and bits are stored natively; exact and temporal types are
//! written as text in SQL Server's own (SSMS) form so nothing rounds. Formatting writes into stack buffers:
//! no allocation per cell.

use std::fmt::Write as _;

use sag_core::{ColumnBuilder, ColumnMeta, Value, ValueKind};
use tiberius::time::{Date, DateTime, DateTime2, DateTimeOffset, SmallDateTime, Time};
use tiberius::{ColumnData, ColumnType};

/// How a column's values are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Native,
    /// `money`/`smallmoney`: the driver decodes them as `f64`; written as text with four decimals.
    Money,
    /// `sql_variant`: values of any type, all written as text.
    Text,
}

/// The type name and kind of a result column.
pub fn column_type(t: ColumnType) -> (&'static str, ValueKind) {
    use ColumnType as C;
    match t {
        C::Null => ("null", ValueKind::Text),
        C::Bit | C::Bitn => ("bit", ValueKind::Bool),
        C::Int1 => ("tinyint", ValueKind::Int),
        C::Int2 => ("smallint", ValueKind::Int),
        C::Int4 => ("int", ValueKind::Int),
        C::Int8 => ("bigint", ValueKind::Int),
        C::Intn => ("int", ValueKind::Int),
        C::Float4 => ("real", ValueKind::Float),
        C::Float8 | C::Floatn => ("float", ValueKind::Float),
        C::Money => ("money", ValueKind::Decimal),
        C::Money4 => ("smallmoney", ValueKind::Decimal),
        C::Decimaln => ("decimal", ValueKind::Decimal),
        C::Numericn => ("numeric", ValueKind::Decimal),
        C::Datetime4 => ("smalldatetime", ValueKind::Timestamp),
        C::Datetime | C::Datetimen => ("datetime", ValueKind::Timestamp),
        C::Daten => ("date", ValueKind::Date),
        C::Timen => ("time", ValueKind::Time),
        C::Datetime2 => ("datetime2", ValueKind::Timestamp),
        C::DatetimeOffsetn => ("datetimeoffset", ValueKind::Timestamp),
        C::Guid => ("uniqueidentifier", ValueKind::Uuid),
        C::BigVarBin => ("varbinary", ValueKind::Binary),
        C::BigBinary => ("binary", ValueKind::Binary),
        C::Image => ("image", ValueKind::Binary),
        C::Udt => ("udt", ValueKind::Binary),
        C::BigVarChar => ("varchar", ValueKind::Text),
        C::BigChar => ("char", ValueKind::Text),
        C::NVarchar => ("nvarchar", ValueKind::Text),
        C::NChar => ("nchar", ValueKind::Text),
        C::Text => ("text", ValueKind::Text),
        C::NText => ("ntext", ValueKind::Text),
        C::Xml => ("xml", ValueKind::Text),
        C::SSVariant => ("sql_variant", ValueKind::Other),
    }
}

/// Column metadata and write mode for each column of a result.
pub fn columns(cols: &[tiberius::Column]) -> (Vec<ColumnMeta>, Vec<Mode>) {
    let mut metas = Vec::with_capacity(cols.len());
    let mut modes = Vec::with_capacity(cols.len());
    for c in cols {
        let t = c.column_type();
        let (name, kind) = column_type(t);
        metas.push(ColumnMeta::new(c.name(), name, kind));
        modes.push(match t {
            ColumnType::Money | ColumnType::Money4 => Mode::Money,
            ColumnType::SSVariant => Mode::Text,
            _ => Mode::Native,
        });
    }
    (metas, modes)
}

/// A small stack buffer for formatting one value.
pub struct Buf {
    b: [u8; 64],
    n: usize,
}

impl Buf {
    pub fn new() -> Self {
        Buf { b: [0; 64], n: 0 }
    }

    pub fn as_str(&self) -> &str {
        // Only ASCII is ever written.
        std::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }

    fn push(&mut self, c: u8) {
        if self.n < self.b.len() {
            self.b[self.n] = c;
            self.n += 1;
        }
    }

    /// `v` as exactly `width` digits (zero padded).
    fn digits(&mut self, mut v: u64, width: usize) {
        let start = self.n;
        for _ in 0..width {
            self.push(b'0');
        }
        let mut i = self.n;
        while i > start {
            i -= 1;
            self.b[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
    }

    /// `v` in decimal, no padding.
    fn uint(&mut self, v: u128) {
        let mut tmp = [0u8; 40];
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
        for &c in &tmp[i..] {
            self.push(c);
        }
    }
}

impl Default for Buf {
    fn default() -> Self {
        Buf::new()
    }
}

impl std::fmt::Write for Buf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if self.n + s.len() > self.b.len() {
            return Err(std::fmt::Error);
        }
        self.b[self.n..self.n + s.len()].copy_from_slice(s.as_bytes());
        self.n += s.len();
        Ok(())
    }
}

/// An exact decimal: `value / 10^scale`, keeping trailing zeros (`decimal(10,2)` 1.5 is `1.50`).
pub fn fmt_decimal(buf: &mut Buf, value: i128, scale: u8) {
    if value < 0 {
        buf.push(b'-');
    }
    let abs = value.unsigned_abs();
    if scale == 0 {
        buf.uint(abs);
        return;
    }
    let p = 10u128.pow(scale as u32);
    buf.uint(abs / p);
    buf.push(b'.');
    let frac = abs % p;
    // Up to 38 fractional digits: pad by hand (u64 is too small for `digits`).
    let mut tmp = [b'0'; 40];
    let mut f = frac;
    let s = scale as usize;
    for i in (0..s).rev() {
        tmp[i] = b'0' + (f % 10) as u8;
        f /= 10;
    }
    for &c in &tmp[..s] {
        buf.push(c);
    }
}

/// `money` arrives as `f64` (the driver divides the scaled integer by 10⁴); rounding back recovers the exact
/// value for amounts below about 9·10¹¹.
pub fn fmt_money(buf: &mut Buf, v: f64) {
    let scaled = (v * 1e4).round();
    fmt_decimal(buf, scaled as i128, 4);
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Days from 0001-01-01 to 1970-01-01.
const DAYS_0001_TO_1970: i64 = 719_162;
/// Days from 1900-01-01 to 1970-01-01.
const DAYS_1900_TO_1970: i64 = 25_567;

fn fmt_ymd(buf: &mut Buf, days_since_1970: i64) {
    let (y, m, d) = civil_from_days(days_since_1970);
    buf.digits(y.max(0) as u64, 4);
    buf.push(b'-');
    buf.digits(m as u64, 2);
    buf.push(b'-');
    buf.digits(d as u64, 2);
}

/// `HH:MM:SS` from seconds since midnight.
fn fmt_hms(buf: &mut Buf, secs: u64) {
    buf.digits(secs / 3600, 2);
    buf.push(b':');
    buf.digits(secs / 60 % 60, 2);
    buf.push(b':');
    buf.digits(secs % 60, 2);
}

/// A `time`/`datetime2` time part: `HH:MM:SS` plus as many fractional digits as the scale.
fn fmt_time_scaled(buf: &mut Buf, increments: u64, scale: u8) {
    let p = 10u64.pow(scale as u32);
    fmt_hms(buf, increments / p);
    if scale > 0 {
        buf.push(b'.');
        buf.digits(increments % p, scale as usize);
    }
}

pub fn fmt_date(buf: &mut Buf, d: Date) {
    fmt_ymd(buf, d.days() as i64 - DAYS_0001_TO_1970);
}

pub fn fmt_time(buf: &mut Buf, t: Time) {
    fmt_time_scaled(buf, t.increments(), t.scale());
}

/// `datetime`: 1/300 s ticks, shown with milliseconds like SSMS (`.997`).
pub fn fmt_datetime(buf: &mut Buf, dt: DateTime) {
    fmt_ymd(buf, dt.days() as i64 - DAYS_1900_TO_1970);
    buf.push(b' ');
    let ms = (dt.seconds_fragments() as u64 * 10 + 1) / 3;
    fmt_hms(buf, ms / 1000);
    buf.push(b'.');
    buf.digits(ms % 1000, 3);
}

/// `smalldatetime`: minute precision, shown with `:00` seconds.
pub fn fmt_smalldatetime(buf: &mut Buf, dt: SmallDateTime) {
    fmt_ymd(buf, dt.days() as i64 - DAYS_1900_TO_1970);
    buf.push(b' ');
    fmt_hms(buf, dt.seconds_fragments() as u64 * 60);
}

pub fn fmt_datetime2(buf: &mut Buf, dt: DateTime2) {
    fmt_ymd(buf, dt.date().days() as i64 - DAYS_0001_TO_1970);
    buf.push(b' ');
    fmt_time(buf, dt.time());
}

/// `datetimeoffset`: the wire value is UTC; shown in its own offset, `2024-01-02 03:04:05.1234567 +05:30`.
pub fn fmt_datetimeoffset(buf: &mut Buf, dto: DateTimeOffset) {
    let dt = dto.datetime2();
    let scale = dt.time().scale();
    let per_sec = 10i64.pow(scale as u32);
    let per_day = 86_400 * per_sec;
    let offset = dto.offset() as i64;
    let total = dt.date().days() as i64 * per_day + dt.time().increments() as i64 + offset * 60 * per_sec;
    let days = total.div_euclid(per_day);
    let inc = total.rem_euclid(per_day) as u64;
    fmt_ymd(buf, days - DAYS_0001_TO_1970);
    buf.push(b' ');
    fmt_time_scaled(buf, inc, scale);
    buf.push(b' ');
    buf.push(if offset < 0 { b'-' } else { b'+' });
    let o = offset.unsigned_abs();
    buf.digits(o / 60, 2);
    buf.push(b':');
    buf.digits(o % 60, 2);
}

/// A `uniqueidentifier` the way SSMS shows it: upper-case, hyphenated.
pub fn fmt_guid(buf: &mut Buf, g: &tiberius::Uuid) {
    let mut tmp = [0u8; 36];
    let s = g.hyphenated().encode_upper(&mut tmp);
    let _ = buf.write_str(s);
}

/// A float as its shortest text; `real` values are widened through it so 0.1 stays 0.1, not 0.100000001.
pub fn f32_to_f64(v: f32) -> f64 {
    let mut buf = Buf::new();
    if write!(buf, "{v}").is_ok() { buf.as_str().parse().unwrap_or(v as f64) } else { v as f64 }
}

/// Writes one cell.
#[inline]
pub fn push_cell(col: &mut ColumnBuilder, data: &ColumnData<'_>, mode: Mode) {
    let mut buf = Buf::new();
    match data {
        ColumnData::U8(Some(v)) => col.push_i64(*v as i64),
        ColumnData::I16(Some(v)) => col.push_i64(*v as i64),
        ColumnData::I32(Some(v)) => col.push_i64(*v as i64),
        ColumnData::I64(Some(v)) => col.push_i64(*v),
        ColumnData::F32(Some(v)) => {
            if mode == Mode::Text {
                let _ = write!(buf, "{v}");
                col.push_str(buf.as_str());
            } else {
                col.push_f64(f32_to_f64(*v));
            }
        }
        ColumnData::F64(Some(v)) => match mode {
            Mode::Native => col.push_f64(*v),
            Mode::Money => {
                fmt_money(&mut buf, *v);
                col.push_str(buf.as_str());
            }
            Mode::Text => {
                let _ = write!(buf, "{v}");
                col.push_str(buf.as_str());
            }
        },
        ColumnData::Bit(Some(b)) => {
            if mode == Mode::Text {
                col.push_str(if *b { "1" } else { "0" });
            } else {
                col.push_bool(*b);
            }
        }
        ColumnData::String(Some(s)) => col.push_str(s),
        ColumnData::Guid(Some(g)) => {
            fmt_guid(&mut buf, g);
            col.push_str(buf.as_str());
        }
        ColumnData::Binary(Some(b)) => {
            if mode == Mode::Text {
                col.push_str(&format!("0x{}", sag_core::format::bytes_to_hex_plain(b).to_ascii_uppercase()));
            } else {
                col.push_bytes(b);
            }
        }
        ColumnData::Numeric(Some(n)) => {
            fmt_decimal(&mut buf, n.value(), n.scale());
            col.push_str(buf.as_str());
        }
        ColumnData::Xml(Some(x)) => {
            let s: &str = x.as_ref().as_ref();
            col.push_str(s);
        }
        ColumnData::DateTime(Some(dt)) => {
            fmt_datetime(&mut buf, *dt);
            col.push_str(buf.as_str());
        }
        ColumnData::SmallDateTime(Some(dt)) => {
            fmt_smalldatetime(&mut buf, *dt);
            col.push_str(buf.as_str());
        }
        ColumnData::Time(Some(t)) => {
            fmt_time(&mut buf, *t);
            col.push_str(buf.as_str());
        }
        ColumnData::Date(Some(d)) => {
            fmt_date(&mut buf, *d);
            col.push_str(buf.as_str());
        }
        ColumnData::DateTime2(Some(dt)) => {
            fmt_datetime2(&mut buf, *dt);
            col.push_str(buf.as_str());
        }
        ColumnData::DateTimeOffset(Some(dto)) => {
            fmt_datetimeoffset(&mut buf, *dto);
            col.push_str(buf.as_str());
        }
        _ => col.push_null(),
    }
}

/// An owned value, for metadata queries.
pub fn to_value(data: &ColumnData<'_>) -> Value {
    let mut buf = Buf::new();
    match data {
        ColumnData::U8(Some(v)) => Value::Int(*v as i64),
        ColumnData::I16(Some(v)) => Value::Int(*v as i64),
        ColumnData::I32(Some(v)) => Value::Int(*v as i64),
        ColumnData::I64(Some(v)) => Value::Int(*v),
        ColumnData::F32(Some(v)) => Value::Float(f32_to_f64(*v)),
        ColumnData::F64(Some(v)) => Value::Float(*v),
        ColumnData::Bit(Some(b)) => Value::Bool(*b),
        ColumnData::String(Some(s)) => Value::Text(s.to_string()),
        ColumnData::Guid(Some(g)) => {
            fmt_guid(&mut buf, g);
            Value::Text(buf.as_str().to_string())
        }
        ColumnData::Binary(Some(b)) => Value::Bytes(b.to_vec()),
        ColumnData::Numeric(Some(n)) => {
            fmt_decimal(&mut buf, n.value(), n.scale());
            Value::Text(buf.as_str().to_string())
        }
        ColumnData::Xml(Some(x)) => Value::Text(x.to_string()),
        ColumnData::DateTime(Some(dt)) => {
            fmt_datetime(&mut buf, *dt);
            Value::Text(buf.as_str().to_string())
        }
        ColumnData::SmallDateTime(Some(dt)) => {
            fmt_smalldatetime(&mut buf, *dt);
            Value::Text(buf.as_str().to_string())
        }
        ColumnData::Time(Some(t)) => {
            fmt_time(&mut buf, *t);
            Value::Text(buf.as_str().to_string())
        }
        ColumnData::Date(Some(d)) => {
            fmt_date(&mut buf, *d);
            Value::Text(buf.as_str().to_string())
        }
        ColumnData::DateTime2(Some(dt)) => {
            fmt_datetime2(&mut buf, *dt);
            Value::Text(buf.as_str().to_string())
        }
        ColumnData::DateTimeOffset(Some(dto)) => {
            fmt_datetimeoffset(&mut buf, *dto);
            Value::Text(buf.as_str().to_string())
        }
        _ => Value::Null,
    }
}

/// The kind of a column from its SQL Server type name (`sys.types`).
pub fn kind_for_type(name: &str) -> ValueKind {
    match name.to_ascii_lowercase().as_str() {
        "bit" => ValueKind::Bool,
        "tinyint" | "smallint" | "int" | "bigint" => ValueKind::Int,
        "real" | "float" => ValueKind::Float,
        "decimal" | "numeric" | "money" | "smallmoney" => ValueKind::Decimal,
        "date" => ValueKind::Date,
        "time" => ValueKind::Time,
        "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => ValueKind::Timestamp,
        "uniqueidentifier" => ValueKind::Uuid,
        "binary" | "varbinary" | "image" | "timestamp" | "rowversion" | "geography" | "geometry" | "hierarchyid" => {
            ValueKind::Binary
        }
        "sql_variant" => ValueKind::Other,
        _ => ValueKind::Text,
    }
}

/// A column's type as SSMS writes it: `nvarchar(50)`, `decimal(10,2)`, `varbinary(max)`, `datetime2(3)`.
pub fn type_display(user_type: &str, system_type: &str, max_length: i64, precision: i64, scale: i64) -> String {
    if !user_type.eq_ignore_ascii_case(system_type) && !user_type.is_empty() {
        // An alias type (`sysname`) or CLR type (`geography`).
        return user_type.to_string();
    }
    let t = system_type.to_ascii_lowercase();
    match t.as_str() {
        "varchar" | "char" | "varbinary" | "binary" => {
            if max_length < 0 {
                format!("{t}(max)")
            } else {
                format!("{t}({max_length})")
            }
        }
        "nvarchar" | "nchar" => {
            if max_length < 0 {
                format!("{t}(max)")
            } else {
                format!("{t}({})", max_length / 2)
            }
        }
        "decimal" | "numeric" => format!("{t}({precision},{scale})"),
        "datetime2" | "time" | "datetimeoffset" => format!("{t}({scale})"),
        "float" if precision != 53 => format!("float({precision})"),
        _ => t,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiberius::numeric::Numeric;

    fn s(f: impl FnOnce(&mut Buf)) -> String {
        let mut b = Buf::new();
        f(&mut b);
        b.as_str().to_string()
    }

    #[test]
    fn decimals() {
        assert_eq!(s(|b| fmt_decimal(b, 150, 2)), "1.50");
        assert_eq!(s(|b| fmt_decimal(b, -5, 2)), "-0.05");
        assert_eq!(s(|b| fmt_decimal(b, 0, 0)), "0");
        assert_eq!(s(|b| fmt_decimal(b, 7, 3)), "0.007");
        let max = 99999999999999999999999999999999999999i128;
        assert_eq!(s(|b| fmt_decimal(b, max, 0)), "99999999999999999999999999999999999999");
        assert_eq!(s(|b| fmt_decimal(b, -max, 38)), "-0.99999999999999999999999999999999999999");
        let n = Numeric::new_with_scale(1234567890123456789012345678, 8);
        assert_eq!(s(|b| fmt_decimal(b, n.value(), n.scale())), "12345678901234567890.12345678");
        assert_eq!(s(|b| fmt_money(b, 123.4567)), "123.4567");
        assert_eq!(s(|b| fmt_money(b, -5.1)), "-5.1000");
        assert_eq!(s(|b| fmt_money(b, 0.0001)), "0.0001");
        assert_eq!(s(|b| fmt_money(b, 214748.3647)), "214748.3647");
    }

    #[test]
    fn dates_and_times() {
        // 2024-01-02 is day 738886 counted from 0001-01-01.
        assert_eq!(s(|b| fmt_date(b, Date::new(738_886))), "2024-01-02");
        assert_eq!(s(|b| fmt_date(b, Date::new(0))), "0001-01-01");
        assert_eq!(s(|b| fmt_date(b, Date::new(3_652_058))), "9999-12-31");
        assert_eq!(s(|b| fmt_time(b, Time::new(111_451_234_567, 7))), "03:05:45.1234567");
        assert_eq!(s(|b| fmt_time(b, Time::new(11_145, 0))), "03:05:45");
        assert_eq!(s(|b| fmt_time(b, Time::new(0, 3))), "00:00:00.000");
        // datetime: 1/300 s ticks.
        assert_eq!(s(|b| fmt_datetime(b, DateTime::new(45_291, 300 * 3600 + 1))), "2024-01-02 01:00:00.003");
        assert_eq!(s(|b| fmt_datetime(b, DateTime::new(45_291, 2))), "2024-01-02 00:00:00.007");
        assert_eq!(s(|b| fmt_datetime(b, DateTime::new(-53_690, 0))), "1753-01-01 00:00:00.000");
        assert_eq!(s(|b| fmt_datetime(b, DateTime::new(2_958_463, 25_919_999))), "9999-12-31 23:59:59.997");
        assert_eq!(s(|b| fmt_smalldatetime(b, SmallDateTime::new(45_291, 184))), "2024-01-02 03:04:00");
        let dt2 = DateTime2::new(Date::new(738_886), Time::new(111_451_234_567, 7));
        assert_eq!(s(|b| fmt_datetime2(b, dt2)), "2024-01-02 03:05:45.1234567");
        // 2024-01-01 21:34:05.12 UTC at +05:30 is 2024-01-02 03:04:05.12 local.
        let utc = DateTime2::new(Date::new(738_885), Time::new((21 * 3600 + 34 * 60 + 5) * 100 + 12, 2));
        assert_eq!(s(|b| fmt_datetimeoffset(b, DateTimeOffset::new(utc, 330))), "2024-01-02 03:04:05.12 +05:30");
        let utc = DateTime2::new(Date::new(738_886), Time::new(3600, 0));
        assert_eq!(s(|b| fmt_datetimeoffset(b, DateTimeOffset::new(utc, -480))), "2024-01-01 17:00:00 -08:00");
    }

    #[test]
    fn guids_and_floats() {
        let g = tiberius::Uuid::parse_str("6f9619ff-8b86-d011-b42d-00c04fc964ff").unwrap();
        assert_eq!(s(|b| fmt_guid(b, &g)), "6F9619FF-8B86-D011-B42D-00C04FC964FF");
        assert_eq!(f32_to_f64(0.1), 0.1);
        assert_eq!(f32_to_f64(1.5), 1.5);
    }

    #[test]
    fn type_names() {
        assert_eq!(type_display("nvarchar", "nvarchar", 100, 0, 0), "nvarchar(50)");
        assert_eq!(type_display("varbinary", "varbinary", -1, 0, 0), "varbinary(max)");
        assert_eq!(type_display("decimal", "decimal", 9, 10, 2), "decimal(10,2)");
        assert_eq!(type_display("datetime2", "datetime2", 8, 27, 7), "datetime2(7)");
        assert_eq!(type_display("sysname", "nvarchar", 256, 0, 0), "sysname");
        assert_eq!(type_display("int", "int", 4, 10, 0), "int");
        assert_eq!(kind_for_type("DateTimeOffset"), ValueKind::Timestamp);
        assert_eq!(kind_for_type("money"), ValueKind::Decimal);
    }
}
