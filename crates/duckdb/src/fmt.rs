//! DuckDB's own text forms for values the grid stores as text, written into a reused buffer.
//!
//! These mirror DuckDB's casts to VARCHAR (dates with `(BC)`, trailing zeros trimmed from fractional
//! seconds, `1 year 2 months 3 days 04:05:06`...), so what the grid shows is what the DuckDB CLI shows.

use std::fmt::Write;

pub const MICROS_PER_SEC: i64 = 1_000_000;

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian (H. Hinnant's algorithm).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[inline]
fn two(out: &mut String, v: u32) {
    out.push((b'0' + (v / 10 % 10) as u8) as char);
    out.push((b'0' + (v % 10) as u8) as char);
}

/// Appends `.digits` for a fraction of `width` digits, without trailing zeros; nothing for zero.
fn fraction(out: &mut String, mut frac: u64, width: u32) {
    if frac == 0 {
        return;
    }
    let mut buf = [b'0'; 9];
    for i in (0..width as usize).rev() {
        buf[i] = b'0' + (frac % 10) as u8;
        frac /= 10;
    }
    let mut end = width as usize;
    while end > 0 && buf[end - 1] == b'0' {
        end -= 1;
    }
    out.push('.');
    // SAFETY: ASCII digits.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[..end]) });
}

/// The date part, `YYYY-MM-DD`, with ` (BC)` for years before 1.
fn date_parts(out: &mut String, days: i64) -> bool {
    let (y, m, d) = civil_from_days(days);
    let (year, bc) = if y <= 0 { (1 - y, true) } else { (y, false) };
    if year < 1000 {
        let _ = write!(out, "{year:04}");
    } else {
        let _ = write!(out, "{year}");
    }
    out.push('-');
    two(out, m);
    out.push('-');
    two(out, d);
    bc
}

/// DATE: days since the epoch.
pub fn date(out: &mut String, days: i32) {
    if days == i32::MAX {
        out.push_str("infinity");
        return;
    }
    if days == -i32::MAX {
        out.push_str("-infinity");
        return;
    }
    if date_parts(out, days as i64) {
        out.push_str(" (BC)");
    }
}

/// Time of day from a count of `units_per_sec` units since midnight (`HH:MM:SS[.fff]`).
pub fn time_of_day(out: &mut String, value: i64, units_per_sec: i64) {
    let secs = value.div_euclid(units_per_sec);
    let frac = value.rem_euclid(units_per_sec) as u64;
    let h = secs / 3600;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    if h >= 100 {
        let _ = write!(out, "{h}");
    } else {
        two(out, h as u32);
    }
    out.push(':');
    two(out, m as u32);
    out.push(':');
    two(out, s as u32);
    fraction(out, frac, digits_of(units_per_sec));
}

fn digits_of(units_per_sec: i64) -> u32 {
    match units_per_sec {
        1 => 0,
        1_000 => 3,
        1_000_000 => 6,
        _ => 9,
    }
}

/// TIMESTAMP in `units_per_sec` units since the epoch (`YYYY-MM-DD HH:MM:SS[.ffffff]`).
pub fn timestamp(out: &mut String, value: i64, units_per_sec: i64) {
    if value == i64::MAX {
        out.push_str("infinity");
        return;
    }
    if value == -i64::MAX {
        out.push_str("-infinity");
        return;
    }
    let per_day = 86_400 * units_per_sec;
    let days = value.div_euclid(per_day);
    let tod = value.rem_euclid(per_day);
    let bc = date_parts(out, days);
    if bc {
        out.push_str(" (BC)");
    }
    out.push(' ');
    time_of_day(out, tod, units_per_sec);
}

/// A UTC offset the way DuckDB prints it: `+05`, `-03:30`, `+00`.
pub fn offset(out: &mut String, secs: i32) {
    let sign = if secs < 0 { '-' } else { '+' };
    let a = secs.unsigned_abs();
    out.push(sign);
    two(out, a / 3600);
    let m = (a / 60) % 60;
    let s = a % 60;
    if m != 0 || s != 0 {
        out.push(':');
        two(out, m);
    }
    if s != 0 {
        out.push(':');
        two(out, s);
    }
}

fn interval_part(out: &mut String, v: i64, name: &str) {
    if v == 0 {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    let _ = write!(out, "{v}");
    out.push_str(name);
    if v != 1 && v != -1 {
        out.push('s');
    }
}

/// INTERVAL, as DuckDB's `IntervalToStringCast`. `out` must be empty (spacing depends on it).
pub fn interval(out: &mut String, months: i32, days: i32, micros: i64) {
    let start = out.len();
    debug_assert_eq!(start, 0);
    if months != 0 {
        let years = months / 12;
        let rest = months - years * 12;
        interval_part(out, years as i64, " year");
        interval_part(out, rest as i64, " month");
    }
    interval_part(out, days as i64, " day");
    if micros != 0 {
        if !out.is_empty() {
            out.push(' ');
        }
        if micros < 0 {
            out.push('-');
        }
        let a = micros.unsigned_abs();
        let h = a / 3_600_000_000;
        let m = (a / 60_000_000) % 60;
        let s = (a / 1_000_000) % 60;
        let f = a % 1_000_000;
        if h < 10 {
            out.push('0');
        }
        let _ = write!(out, "{h}");
        out.push(':');
        two(out, m as u32);
        out.push(':');
        two(out, s as u32);
        fraction(out, f, 6);
    } else if out.is_empty() {
        out.push_str("00:00:00");
    }
}

/// Unsigned 128-bit integer as decimal digits into `buf`, returning the used tail.
fn u128_digits(mut v: u128, buf: &mut [u8; 40]) -> &[u8] {
    let mut i = buf.len();
    if v <= u64::MAX as u128 {
        let mut w = v as u64;
        loop {
            i -= 1;
            buf[i] = b'0' + (w % 10) as u8;
            w /= 10;
            if w == 0 {
                break;
            }
        }
        return &buf[i..];
    }
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

/// A scaled integer (DECIMAL) as text, keeping all `scale` digits like DuckDB does.
pub fn decimal_i128(out: &mut String, v: i128, scale: u32) {
    let mut buf = [0u8; 40];
    let digits = u128_digits(v.unsigned_abs(), &mut buf);
    if v < 0 {
        out.push('-');
    }
    push_scaled(out, digits, scale);
}

/// An unsigned 128-bit integer (UHUGEINT).
pub fn u128_text(out: &mut String, v: u128) {
    let mut buf = [0u8; 40];
    let digits = u128_digits(v, &mut buf);
    // SAFETY: ASCII digits.
    out.push_str(unsafe { std::str::from_utf8_unchecked(digits) });
}

/// Inserts a decimal point `scale` digits from the right of `digits` (ASCII), padding with zeros.
pub fn push_scaled(out: &mut String, digits: &[u8], scale: u32) {
    let scale = scale as usize;
    // SAFETY (all from_utf8_unchecked below): `digits` holds ASCII digits only.
    if scale == 0 {
        out.push_str(unsafe { std::str::from_utf8_unchecked(digits) });
    } else if digits.len() > scale {
        let (int, frac) = digits.split_at(digits.len() - scale);
        out.push_str(unsafe { std::str::from_utf8_unchecked(int) });
        out.push('.');
        out.push_str(unsafe { std::str::from_utf8_unchecked(frac) });
    } else {
        out.push_str("0.");
        for _ in digits.len()..scale {
            out.push('0');
        }
        out.push_str(unsafe { std::str::from_utf8_unchecked(digits) });
    }
}

/// BIT: DuckDB stores a padding count in the first byte, then the bits (padding bits first).
pub fn bits(out: &mut String, data: &[u8]) {
    let Some((&pad, rest)) = data.split_first() else { return };
    for (i, byte) in rest.iter().enumerate() {
        let first = if i == 0 { pad.min(8) as usize } else { 0 };
        for bit in first..8 {
            out.push(if byte & (1 << (7 - bit)) != 0 { '1' } else { '0' });
        }
    }
}

/// BIGNUM: a 3-byte header (sign in the top bit, inverted for negatives) and big-endian magnitude bytes.
pub fn bignum(out: &mut String, data: &[u8]) {
    if data.len() < 4 {
        out.push_str("NULL");
        return;
    }
    let negative = data[0] & 0x80 == 0;
    let bytes: Vec<u8> = data[3..].iter().map(|b| if negative { !b } else { *b }).collect();
    // Magnitude as base-1e9 limbs (little endian), built by multiplying in each byte.
    let mut limbs: Vec<u32> = vec![0];
    for b in bytes {
        let mut carry = b as u64;
        for l in limbs.iter_mut() {
            let v = (*l as u64) * 256 + carry;
            *l = (v % 1_000_000_000) as u32;
            carry = v / 1_000_000_000;
        }
        while carry > 0 {
            limbs.push((carry % 1_000_000_000) as u32);
            carry /= 1_000_000_000;
        }
    }
    while limbs.len() > 1 && *limbs.last().unwrap() == 0 {
        limbs.pop();
    }
    if negative && !(limbs.len() == 1 && limbs[0] == 0) {
        out.push('-');
    }
    let mut it = limbs.iter().rev();
    if let Some(first) = it.next() {
        let _ = write!(out, "{first}");
    }
    for l in it {
        let _ = write!(out, "{l:09}");
    }
}

/// The shortest decimal text of an `f32`, read back as `f64`, so `0.1::FLOAT` shows as `0.1` and not
/// `0.10000000149011612`.
pub fn f32_as_f64(v: f32, scratch: &mut String) -> f64 {
    if !v.is_finite() {
        return v as f64;
    }
    scratch.clear();
    let _ = write!(scratch, "{v}");
    scratch.parse::<f64>().unwrap_or(v as f64)
}

/// BLOB text as DuckDB prints it: printable ASCII as is, everything else `\xHH`.
pub fn blob(out: &mut String, data: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in data {
        if (0x20..0x7f).contains(&b) && b != b'\\' && b != b'\'' && b != b'"' {
            out.push(b as char);
        } else {
            out.push('\\');
            out.push('x');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(f: impl FnOnce(&mut String)) -> String {
        let mut o = String::new();
        f(&mut o);
        o
    }

    #[test]
    fn dates() {
        assert_eq!(s(|o| date(o, 0)), "1970-01-01");
        assert_eq!(s(|o| date(o, 19_724)), "2024-01-02");
        assert_eq!(s(|o| date(o, -719_162)), "0001-01-01");
        assert_eq!(s(|o| date(o, -719_163)), "0001-12-31 (BC)");
        assert_eq!(s(|o| date(o, i32::MAX)), "infinity");
        assert_eq!(s(|o| date(o, -i32::MAX)), "-infinity");
        assert_eq!(s(|o| date(o, 2_932_897)), "10000-01-01");
    }

    #[test]
    fn timestamps_and_times() {
        assert_eq!(s(|o| timestamp(o, 1_704_164_645_120_000, 1_000_000)), "2024-01-02 03:04:05.12");
        assert_eq!(s(|o| timestamp(o, 1_704_164_645, 1)), "2024-01-02 03:04:05");
        assert_eq!(s(|o| timestamp(o, 1_704_164_645_123_456_789, 1_000_000_000)), "2024-01-02 03:04:05.123456789");
        assert_eq!(s(|o| timestamp(o, -1, 1_000_000)), "1969-12-31 23:59:59.999999");
        assert_eq!(s(|o| timestamp(o, i64::MAX, 1_000_000)), "infinity");
        assert_eq!(s(|o| time_of_day(o, 3_723_500_000, 1_000_000)), "01:02:03.5");
        assert_eq!(s(|o| offset(o, -5 * 3600)), "-05");
        assert_eq!(s(|o| offset(o, 5 * 3600 + 1800)), "+05:30");
    }

    #[test]
    fn intervals() {
        let i = |m, d, us| s(|o| interval(o, m, d, us));
        assert_eq!(i(14, 3, 14_706_789_000), "1 year 2 months 3 days 04:05:06.789");
        assert_eq!(i(0, 0, -36 * 3_600_000_000), "-36:00:00");
        assert_eq!(i(0, 0, 0), "00:00:00");
        assert_eq!(i(0, 1, -1_000_000), "1 day -00:00:01");
        assert_eq!(i(-1, 0, 0), "-1 month");
        assert_eq!(i(0, 0, 100 * 3_600_000_000 + 300_000_000), "100:05:00");
    }

    #[test]
    fn decimals() {
        assert_eq!(s(|o| decimal_i128(o, 1_234_500, 4)), "123.4500");
        assert_eq!(s(|o| decimal_i128(o, -50, 2)), "-0.50");
        assert_eq!(s(|o| decimal_i128(o, 5, 3)), "0.005");
        assert_eq!(s(|o| decimal_i128(o, i128::MAX, 0)), "170141183460469231731687303715884105727");
        assert_eq!(s(|o| u128_text(o, u128::MAX)), "340282366920938463463374607431768211455");
    }

    #[test]
    fn bits_and_bignums() {
        assert_eq!(s(|o| bits(o, &[5, 253])), "101");
        assert_eq!(s(|o| bits(o, &[0, 0b1010_0000, 0xff])), "1010000011111111");
        // 258 = 0x0102, positive: header 0x800002.
        assert_eq!(s(|o| bignum(o, &[0x80, 0x00, 0x02, 0x01, 0x02])), "258");
        // -258: header and bytes inverted.
        assert_eq!(s(|o| bignum(o, &[0x7f, 0xff, 0xfd, 0xfe, 0xfd])), "-258");
    }

    #[test]
    fn floats_and_blobs() {
        let mut scratch = String::new();
        assert_eq!(f32_as_f64(0.1, &mut scratch), 0.1f64);
        assert_eq!(s(|o| blob(o, b"ab\x00\xff")), "ab\\x00\\xFF");
    }
}
