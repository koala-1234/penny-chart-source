//! Small JavaScript-compatible helpers shared by the stage-2 modules of the price-history / coin bundle
//! (each `#[path]`-includes this file, so lib.rs stays untouched). Date.parse and toISOString subsets, UTF-16 safe
//! encodeURIComponent, and the "@@key|{params}" error token the proxies turn into L10N messages.
#![allow(dead_code)]
use serde_json::Value;

/// Days since 1970-01-01 of a proleptic Gregorian date (month 1..=12, any day; days past the month end roll over like Date.UTC).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// new Date(ms).toISOString(); None where JS throws a RangeError (NaN or beyond +-8.64e15).
pub fn iso(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    let ms = ms.trunc() as i64;
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (y, m, d) = civil_from_days(days);
    let year = if (0..=9999).contains(&y) { format!("{:04}", y) } else if y < 0 { format!("-{:06}", -y) } else { format!("+{:06}", y) };
    Some(format!("{}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", year, m, d, rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000))
}

/// `YYYY-MM-DD` of a UTC millisecond time (kstDay and friends); `shift_ms` is added first.
pub fn utc_day(ms: f64, shift_ms: f64) -> String {
    let (y, m, d) = civil_from_days(((ms + shift_ms) / 86_400_000.0).floor() as i64);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn digits(b: &[u8], i: &mut usize, n: usize) -> Option<i64> {
    if *i + n > b.len() || !b[*i..*i + n].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let v = std::str::from_utf8(&b[*i..*i + n]).ok()?.parse().ok()?;
    *i += n;
    Some(v)
}

/// Date.parse for the shapes the app meets: ISO 8601 (date, date-time, `Z` or +-hh:mm / +-hhmm, any fraction digits,
/// ` ` instead of `T`) and the RFC 1123 text of HTTP dates. Anything else is NaN. A date-time without an offset is read as UTC
/// here (JS reads local time; stored candle timestamps always carry an offset).
pub fn parse_date(s: &str) -> f64 {
    let b = s.as_bytes();
    let mut i = 0;
    let year = if b.first() == Some(&b'+') || b.first() == Some(&b'-') {
        let neg = b[0] == b'-';
        i = 1;
        match digits(b, &mut i, 6) { Some(v) => if neg { -v } else { v }, None => return f64::NAN }
    } else if let Some(v) = digits(b, &mut i, 4) {
        v
    } else {
        return rfc1123(s);
    };
    let (mut mo, mut d) = (1, 1);
    if b.get(i) == Some(&b'-') {
        i += 1;
        mo = match digits(b, &mut i, 2) { Some(v) if (1..=12).contains(&v) => v, _ => return f64::NAN };
        if b.get(i) == Some(&b'-') {
            i += 1;
            d = match digits(b, &mut i, 2) { Some(v) if (1..=31).contains(&v) => v, _ => return f64::NAN };
        }
    }
    let day = days_from_civil(year, mo, d) as f64 * 86_400_000.0;
    if i == b.len() {
        return day;
    }
    if b[i] != b'T' && b[i] != b't' && b[i] != b' ' {
        return f64::NAN;
    }
    i += 1;
    let h = match digits(b, &mut i, 2) { Some(v) if v <= 24 => v, _ => return f64::NAN };
    if b.get(i) != Some(&b':') {
        return f64::NAN;
    }
    i += 1;
    let mi = match digits(b, &mut i, 2) { Some(v) if v <= 59 => v, _ => return f64::NAN };
    let (mut sec, mut frac) = (0, 0f64);
    if b.get(i) == Some(&b':') {
        i += 1;
        sec = match digits(b, &mut i, 2) { Some(v) if v <= 59 => v, _ => return f64::NAN };
        if b.get(i) == Some(&b'.') || b.get(i) == Some(&b',') {
            i += 1;
            let st = i;
            while i < b.len() && b[i].is_ascii_digit() { i += 1; }
            if i == st { return f64::NAN; }
            let t: String = s[st..i].chars().take(3).collect();
            frac = format!("{:0<3}", t).parse::<f64>().unwrap_or(0.0);
        }
    }
    if h == 24 && (mi != 0 || sec != 0 || frac != 0.0) {
        return f64::NAN;
    }
    let mut off = 0f64;
    match b.get(i) {
        None => {}
        Some(b'Z') | Some(b'z') => i += 1,
        Some(&sg) if sg == b'+' || sg == b'-' => {
            i += 1;
            let oh = match digits(b, &mut i, 2) { Some(v) if v <= 23 => v, _ => return f64::NAN };
            if b.get(i) == Some(&b':') { i += 1; }
            let om = match digits(b, &mut i, 2) { Some(v) if v <= 59 => v, _ => return f64::NAN };
            off = ((oh * 60 + om) * 60_000) as f64 * if sg == b'-' { -1.0 } else { 1.0 };
        }
        _ => return f64::NAN,
    }
    if i != b.len() {
        return f64::NAN;
    }
    day + (h * 3_600_000 + mi * 60_000 + sec * 1000) as f64 + frac - off
}

fn rfc1123(s: &str) -> f64 {
    const MON: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let t = s.trim();
    let t = match t.split_once(',') { Some((_, r)) => r.trim(), None => t };
    let p: Vec<&str> = t.split_whitespace().collect();
    if p.len() < 4 {
        return f64::NAN;
    }
    let Ok(d) = p[0].parse::<i64>() else { return f64::NAN };
    let Some(mo) = MON.iter().position(|m| p[1].to_ascii_lowercase().starts_with(m)) else { return f64::NAN };
    let Ok(y) = p[2].parse::<i64>() else { return f64::NAN };
    let tm: Vec<&str> = p[3].split(':').collect();
    if tm.len() < 2 || tm.len() > 3 {
        return f64::NAN;
    }
    let n: Vec<Option<i64>> = tm.iter().map(|x| x.parse().ok()).collect();
    if n.iter().any(|x| x.is_none()) {
        return f64::NAN;
    }
    let (h, mi, sec) = (n[0].unwrap(), n[1].unwrap(), n.get(2).copied().flatten().unwrap_or(0));
    let zone = p.get(4).copied().unwrap_or("GMT");
    let off = match zone.to_ascii_uppercase().as_str() {
        "GMT" | "UTC" | "UT" | "Z" => 0,
        z if (z.starts_with('+') || z.starts_with('-')) && z.len() == 5 => match z[1..].parse::<i64>() {
            Ok(v) => (v / 100 * 60 + v % 100) * if z.starts_with('-') { -1 } else { 1 },
            Err(_) => return f64::NAN,
        },
        _ => return f64::NAN,
    };
    (days_from_civil(y, mo as i64 + 1, d) * 86_400_000 + h * 3_600_000 + mi * 60_000 + sec * 1000 - off * 60_000) as f64
}

/// Math.round
pub fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// encodeURIComponent
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Error text for a localized message: the proxy turns "@@key" / "@@key|{params}" into L(key, params).
pub fn tok(key: &str) -> String {
    format!("@@{key}")
}
pub fn tok_p(key: &str, params: Value) -> String {
    format!("@@{key}|{}", params)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates() {
        assert_eq!(parse_date("2024-01-05T00:00:00.123456Z"), 1704412800123.0);
        assert_eq!(parse_date("2024-02-30T00:00:00Z"), 1709251200000.0);
        assert_eq!(parse_date("2024-01-05T00:00:00+0900"), 1704380400000.0);
        assert_eq!(parse_date("Wed, 21 Oct 2015 07:28:00 GMT"), 1445412480000.0);
        assert!(parse_date("2024-1-5T00:00:00Z").is_nan());
        assert_eq!(iso(1704412800123.0).unwrap(), "2024-01-05T00:00:00.123Z");
    }
}
