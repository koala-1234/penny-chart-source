//! JavaScript number/date semantics needed to write the same bytes as history-store.cjs:
//! `String(number)`, `Number(string)`, `Date.parse`, `Date#toISOString`, JSON string escaping.

/// ECMAScript `Number::toString(10)` (what `String(x)` and `JSON.stringify(x)` print).
pub fn js_num(f: f64) -> String {
    let mut s = String::new();
    push_js_num(&mut s, f);
    s
}

pub fn push_js_num(out: &mut String, f: f64) {
    if f.is_nan() {
        out.push_str("NaN");
        return;
    }
    if f == 0.0 {
        out.push('0');
        return;
    }
    if f.is_infinite() {
        out.push_str(if f < 0.0 { "-Infinity" } else { "Infinity" });
        return;
    }
    if f < 0.0 {
        out.push('-');
    }
    let a = f.abs();
    if a < 9.007_199_254_740_992e15 && a.fract() == 0.0 {
        // integers are by far the common case (UTC seconds, volumes)
        use std::fmt::Write;
        let _ = write!(out, "{}", a as u64);
        return;
    }
    // Prices: a value that is exactly m / 10^k (k <= 6 decimals, m < 1e15) prints as those digits. Below 1e15 a decimal
    // reads back to one double only, so no shorter or other text can name it; a candidate ending in 0 means a shorter
    // k was missed (rounding of a*10^k), and anything unsure takes the general path below.
    if a < 1e15 {
        let mut p = 1.0f64;
        let mut pu = 1u64;
        for k in 1..=6usize {
            p *= 10.0;
            pu *= 10;
            let m = (a * p).round();
            if m >= 1e15 {
                break;
            }
            if m / p == a {
                let m = m as u64;
                if m % 10 == 0 {
                    break;
                }
                use std::fmt::Write;
                let _ = write!(out, "{}.{:0k$}", m / pu, m % pu, k = k);
                return;
            }
        }
    }
    // Shortest round-trip digits from Rust's `{:e}` ("1.2345e-7"), laid out by the ECMAScript rules.
    let e = format!("{:e}", a);
    let (mant, exp) = e.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp + 1;
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let e1 = n - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if e1 < 0 { '-' } else { '+' });
        out.push_str(&e1.abs().to_string());
    }
}

/// `JSON.stringify` of a number: non-finite values become `null`.
pub fn push_json_num(out: &mut String, f: f64) {
    if f.is_finite() {
        push_js_num(out, f);
    } else {
        out.push_str("null");
    }
}

/// JSON string literal exactly as `JSON.stringify` writes it.
pub fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    let mut start = 0;
    for (i, c) in s.char_indices() {
        let esc: Option<&str> = match c {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{8}' => Some("\\b"),
            '\u{c}' => Some("\\f"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            c if (c as u32) < 0x20 => None,
            _ => continue,
        };
        out.push_str(&s[start..i]);
        match esc {
            Some(e) => out.push_str(e),
            None => out.push_str(&format!("\\u{:04x}", c as u32)),
        }
        start = i + c.len_utf8();
    }
    out.push_str(&s[start..]);
    out.push('"');
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// `Number(string)`.
pub fn js_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_space);
    if t.is_empty() {
        return 0.0;
    }
    let b = t.as_bytes();
    if b.len() > 2 && b[0] == b'0' {
        let radix = match b[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            let mut v = 0f64;
            for c in t[2..].chars() {
                match c.to_digit(radix) {
                    Some(d) => v = v * radix as f64 + d as f64,
                    None => return f64::NAN,
                }
            }
            return v;
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust also accepts "inf", "nan" and "1_0"-like forms JS rejects: allow only decimal literal characters.
    if !b.iter().all(|c| matches!(c, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E')) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

// ---- civil date arithmetic (Howard Hinnant) ----
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn local_offset_ms(civil_ms: i64) -> i64 {
    // Wall-clock time without an offset is local time in `Date.parse`. Offset of the system zone at that time.
    use jiff::{civil::DateTime, tz::TimeZone};
    let secs = civil_ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let (y, m, d) = civil_from_days(days);
    let dt = DateTime::new(y as i16, m as i8, d as i8, (rem / 3600) as i8, ((rem / 60) % 60) as i8, (rem % 60) as i8, 0);
    let Ok(dt) = dt else { return 0 };
    let tz = TimeZone::system();
    match tz.to_ambiguous_zoned(dt).compatible() {
        Ok(z) => (secs - z.timestamp().as_second()) * 1000,
        Err(_) => 0,
    }
}

fn digits(b: &[u8]) -> Option<i64> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(b.iter().fold(0i64, |a, c| a * 10 + (c - b'0') as i64))
}

/// `Date.parse(text)` for the ISO 8601 shapes the app stores and sends (V8 legacy shapes with a space are read too).
/// NaN when the text is not understood.
pub fn parse_date(text: &str) -> f64 {
    let b = text.as_bytes();
    // fast path: 2025-01-02T09:30:00.000Z (what toISOString writes and the app stores)
    if b.len() == 24 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' && b[19] == b'.' && b[23] == b'Z' {
        if let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s), Some(ms)) =
            (digits(&b[0..4]), digits(&b[5..7]), digits(&b[8..10]), digits(&b[11..13]), digits(&b[14..16]), digits(&b[17..19]), digits(&b[20..23]))
        {
            if (1..=12).contains(&mo) && (1..=31).contains(&d) && h < 24 && mi < 60 && s < 60 {
                return ((days_from_civil(y, mo, d) * 24 + h) * 60 * 60 + mi * 60 + s) as f64 * 1000.0 + ms as f64;
            }
        }
    }
    parse_date_slow(text)
}

fn parse_date_slow(text: &str) -> f64 {
    let b = text.trim().as_bytes();
    let mut i;
    let (year, sign_year) = if !b.is_empty() && (b[0] == b'+' || b[0] == b'-') {
        if b.len() < 7 {
            return f64::NAN;
        }
        let Some(y) = digits(&b[1..7]) else { return f64::NAN };
        i = 7;
        (if b[0] == b'-' { -y } else { y }, true)
    } else {
        if b.len() < 4 {
            return f64::NAN;
        }
        let Some(y) = digits(&b[0..4]) else { return f64::NAN };
        i = 4;
        (y, false)
    };
    let _ = sign_year;
    let (mut month, mut day) = (1, 1);
    if i < b.len() && b[i] == b'-' {
        if b.len() < i + 3 {
            return f64::NAN;
        }
        let Some(m) = digits(&b[i + 1..i + 3]) else { return f64::NAN };
        month = m;
        i += 3;
        if i < b.len() && b[i] == b'-' {
            if b.len() < i + 3 {
                return f64::NAN;
            }
            let Some(d) = digits(&b[i + 1..i + 3]) else { return f64::NAN };
            day = d;
            i += 3;
        }
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return f64::NAN;
    }
    let date_ms = days_from_civil(year, month, day) * 86_400_000;
    if i == b.len() {
        return date_ms as f64; // date only: UTC
    }
    if b[i] != b'T' && b[i] != b't' && b[i] != b' ' {
        return f64::NAN;
    }
    i += 1;
    if b.len() < i + 5 {
        return f64::NAN;
    }
    let (Some(h), Some(mi)) = (digits(&b[i..i + 2]), digits(&b[i + 3..i + 5])) else { return f64::NAN };
    if b[i + 2] != b':' {
        return f64::NAN;
    }
    i += 5;
    let (mut s, mut frac_ms) = (0, 0);
    if i < b.len() && b[i] == b':' {
        if b.len() < i + 3 {
            return f64::NAN;
        }
        let Some(sec) = digits(&b[i + 1..i + 3]) else { return f64::NAN };
        s = sec;
        i += 3;
        if i < b.len() && (b[i] == b'.' || b[i] == b',') {
            let st = i + 1;
            let mut j = st;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j == st {
                return f64::NAN;
            }
            let mut v = 0;
            for k in 0..3 {
                v = v * 10 + if st + k < j { (b[st + k] - b'0') as i64 } else { 0 };
            }
            frac_ms = v;
            i = j;
        }
    }
    if h > 24 || mi > 59 || s > 59 || (h == 24 && (mi > 0 || s > 0 || frac_ms > 0)) {
        return f64::NAN;
    }
    let wall = date_ms + ((h * 60 + mi) * 60 + s) * 1000 + frac_ms;
    if i == b.len() {
        return (wall - local_offset_ms(wall)) as f64; // no offset: local time
    }
    if b[i] == b'Z' || b[i] == b'z' {
        return if i + 1 == b.len() { wall as f64 } else { f64::NAN };
    }
    if b[i] == b'+' || b[i] == b'-' {
        let neg = b[i] == b'-';
        let rest = &b[i + 1..];
        let (oh, om) = match rest.len() {
            5 if rest[2] == b':' => (digits(&rest[0..2]), digits(&rest[3..5])),
            4 => (digits(&rest[0..2]), digits(&rest[2..4])),
            2 => (digits(&rest[0..2]), Some(0)),
            _ => return f64::NAN,
        };
        let (Some(oh), Some(om)) = (oh, om) else { return f64::NAN };
        let off = (oh * 60 + om) * 60_000;
        return (wall - if neg { -off } else { off }) as f64;
    }
    f64::NAN
}

/// `new Date(ms).toISOString()` (valid for the ranges stored: years 0000-9999).
pub fn iso(ms: f64) -> String {
    let ms = ms as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let ys = if (0..=9999).contains(&y) {
        format!("{:04}", y)
    } else if y < 0 {
        format!("-{:06}", -y)
    } else {
        format!("+{:06}", y)
    };
    format!("{}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", ys, m, d, rem / 3_600_000, (rem / 60_000) % 60, (rem / 1000) % 60, rem % 1000)
}

/// `toISOString().slice(0, 7)`.
pub fn month_of_ms(ms: f64) -> String {
    let s = iso(ms);
    let end = s.find('T').map(|t| t - 3).unwrap_or(s.len());
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numbers() {
        assert_eq!(js_num(100.0), "100");
        assert_eq!(js_num(12.5), "12.5");
        assert_eq!(js_num(1e21), "1e+21");
        assert_eq!(js_num(1e-7), "1e-7");
        assert_eq!(js_num(0.000001), "0.000001");
        assert_eq!(js_num(123456789012345680000.0), "123456789012345680000");
        assert_eq!(js_num(-1.5e-10), "-1.5e-10");
        assert_eq!(js_num(0.1 + 0.2), "0.30000000000000004");
    }
    #[test]
    fn dates() {
        assert_eq!(parse_date("2025-01-02T09:30:00.000Z"), 1735810200000.0);
        assert_eq!(parse_date("2025-01-02"), 1735776000000.0);
        assert_eq!(parse_date("2025-01-02T18:30:00+09:00"), 1735810200000.0);
        assert!(parse_date("hello").is_nan());
        assert_eq!(iso(1735810200000.0), "2025-01-02T09:30:00.000Z");
        assert_eq!(js_to_number(" 12 "), 12.0);
        assert!(js_to_number("abc").is_nan());
        assert_eq!(js_to_number(""), 0.0);
        assert_eq!(js_to_number("0x10"), 16.0);
    }
}

#[cfg(test)]
mod js_num_fast_path_tests {
    /// The ryu fast path must print exactly what the general (ECMAScript layout) path prints.
    #[test]
    fn fast_path_matches_general_layout() {
        fn general(a: f64) -> String {
            let e = format!("{:e}", a);
            let (mant, exp) = e.split_once('e').unwrap();
            let exp: i32 = exp.parse().unwrap();
            let digits: String = mant.chars().filter(|c| *c != '.').collect();
            let k = digits.len() as i32;
            let n = exp + 1;
            if k <= n && n <= 21 {
                format!("{digits}{}", "0".repeat((n - k) as usize))
            } else if 0 < n && n <= 21 {
                format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
            } else if -6 < n && n <= 0 {
                format!("0.{}{digits}", "0".repeat((-n) as usize))
            } else {
                String::from("exp")
            }
        }
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut checked = 0;
        for i in 0..400_000u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let scale = [1.0, 10.0, 100.0, 1e3, 1e4, 1e6, 1e8, 0.01, 1e-5][(i % 9) as usize];
            let a = ((x % 100_000_000) as f64 / 1000.0) * scale + (i as f64) * 1e-7;
            if a == 0.0 || a.fract() == 0.0 {
                continue;
            }
            let g = general(a);
            if g == "exp" {
                continue;
            }
            assert_eq!(super::js_num(a), g, "{a:e}");
            checked += 1;
        }
        assert!(checked > 300_000);
        for a in [189.23, 0.1, 0.3, 1.5, 123.456, 0.000_001_5, 99_999.99, 1e-6 * 3.0, 182_400.5, 4_503_599_627_370_495.5] {
            let g = general(a);
            if g != "exp" {
                assert_eq!(super::js_num(a), g);
            }
        }
    }
}
