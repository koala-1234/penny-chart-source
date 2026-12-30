//! Helpers shared by the stage-2 market modules (market_widgets, options_chain, seasonality_data, previous_close,
//! sentiment, yahoo_auth, desk_services). Each module `#[path]`-includes this file (no lib.rs edit), so there is no shared
//! state here. They reproduce the JS behaviour the originals lean on: Date.now / toISOString / Date.parse, the
//! localized-string table the proxy hands over, the "Yahoo chart" GET, and one-job-per-key de-duplication.
#![allow(dead_code)]
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};

/// Date.now(). `PENNY_FIXED_NOW_MS` freezes it for the contract tests (the JS side patches Date.now the same way).
pub fn now_ms() -> f64 {
    if let Ok(v) = std::env::var("PENNY_FIXED_NOW_MS") {
        if let Ok(n) = v.parse::<f64>() {
            return n;
        }
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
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

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// new Date(ms).toISOString(); a non-finite ms is JS's RangeError.
pub fn iso(ms: f64) -> Result<String, String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return Err("Invalid time value".into());
    }
    let t = ms.trunc() as i64;
    let (days, rem) = (t.div_euclid(86_400_000), t.rem_euclid(86_400_000));
    let (y, m, d) = civil_from_days(days);
    let ys = if (0..=9999).contains(&y) { format!("{y:04}") } else { format!("{}{:06}", if y < 0 { '-' } else { '+' }, y.abs()) };
    Ok(format!("{ys}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem % 3_600_000 / 60_000, rem % 60_000 / 1000, rem % 1000))
}

/// new Date(ms).toISOString().slice(0,10)
pub fn day_of(ms: f64) -> Result<String, String> {
    iso(ms).map(|s| s[..10].to_string())
}

/// (year, month 1..12, day 1..31, weekday 0=Sunday) of the UTC date of ms
pub fn ymd_dow(ms: f64) -> (i64, i64, i64, i64) {
    let days = (ms / 86_400_000.0).floor() as i64;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, (days + 4).rem_euclid(7))
}

/// Date.parse of "YYYY-MM-DD" (V8 accepts day 1..31 in every month and rolls over) or "YYYY-MM-DDT00:00:00Z"; other text is NaN here.
pub fn parse_date(s: &str) -> f64 {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b.get(r).map_or(false, |x| x.iter().all(u8::is_ascii_digit));
    if !(b.len() >= 10 && digits(0..4) && b[4] == b'-' && digits(5..7) && b[7] == b'-' && digits(8..10)) {
        return f64::NAN;
    }
    if b.len() != 10 && &s[10..] != "T00:00:00Z" {
        return f64::NAN;
    }
    let (y, m, d): (i64, i64, i64) = (s[0..4].parse().unwrap(), s[5..7].parse().unwrap(), s[8..10].parse().unwrap());
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return f64::NAN;
    }
    (days_from_civil(y, m, 1) + d - 1) as f64 * 86_400_000.0
}

/// America/New_York UTC offset in ms at instant ms (US rules since 2007: second Sunday of March 02:00 local to first Sunday of November 02:00 local).
pub fn ny_offset_ms(ms: f64) -> f64 {
    let (y, ..) = ymd_dow(ms);
    let nth_sunday = |month: i64, n: i64| {
        let first = days_from_civil(y, month, 1);
        let dow = (first + 4).rem_euclid(7);
        first + (7 - dow) % 7 + 7 * (n - 1)
    };
    let start = nth_sunday(3, 2) as f64 * 86_400_000.0 + 7.0 * 3_600_000.0; // 02:00 EST = 07:00 UTC
    let end = nth_sunday(11, 1) as f64 * 86_400_000.0 + 6.0 * 3_600_000.0; // 02:00 EDT = 06:00 UTC
    if ms >= start && ms < end { -4.0 * 3_600_000.0 } else { -5.0 * 3_600_000.0 }
}

/// encodeURIComponent
pub fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// Localized texts (main-locale L()) the proxy hands over once per language: key -> text.
#[derive(Default)]
pub struct Strings(RwLock<Option<HashMap<String, String>>>);
impl Strings {
    pub const fn new() -> Self {
        Strings(RwLock::new(None))
    }
    pub fn set(&self, json: &str) {
        if let Ok(m) = serde_json::from_str::<HashMap<String, String>>(json) {
            *self.0.write().unwrap() = Some(m);
        }
    }
    /// L(key); an unknown key returns the key itself (the proxy sends every key the module uses)
    pub fn l(&self, key: &str) -> String {
        self.0.read().unwrap().as_ref().and_then(|m| m.get(key)).cloned().unwrap_or_else(|| key.to_string())
    }
}

/// An Error with the extra fields the JS callers read (status / code).
#[derive(Debug, Clone, Default)]
pub struct JsErr {
    pub message: String,
    pub code: Option<String>,
    pub status: Option<u16>,
}
impl JsErr {
    pub fn new(m: impl Into<String>) -> Self {
        JsErr { message: m.into(), ..Default::default() }
    }
    pub fn with(m: impl Into<String>, code: &str, status: u16) -> Self {
        JsErr { message: m.into(), code: Some(code.into()), status: Some(status) }
    }
    pub fn http(status: u16) -> Self {
        JsErr { message: format!("HTTP {status}"), code: None, status: Some(status) }
    }
}
impl From<anyhow::Error> for JsErr {
    fn from(e: anyhow::Error) -> Self {
        JsErr::new(format!("{e}"))
    }
}
impl From<String> for JsErr {
    fn from(e: String) -> Self {
        JsErr::new(e)
    }
}
impl From<&str> for JsErr {
    fn from(e: &str) -> Self {
        JsErr::new(e)
    }
}

/// One running job per key (the JS `pending` Map of promises): later callers wait for the first one's result.
pub struct Flight<T>(Mutex<HashMap<String, Arc<tokio::sync::OnceCell<T>>>>);
impl<T: Clone> Flight<T> {
    pub fn new() -> Self {
        Flight(Mutex::new(HashMap::new()))
    }
    pub async fn run<F: Future<Output = T>>(&self, key: &str, job: F) -> T {
        let cell = self.0.lock().unwrap().entry(key.to_string()).or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())).clone();
        let v = cell.get_or_init(|| job).await.clone();
        let mut g = self.0.lock().unwrap();
        if g.get(key).map_or(false, |c| Arc::ptr_eq(c, &cell)) {
            g.remove(key);
        }
        v
    }
}

/// fetch(url, {headers}) -> r.json() with `!r.ok` as Error('HTTP '+status). `ua` None sends no User-Agent.
pub async fn fetch_json(url: &str, headers: &[(&str, &str)], timeout_ms: u64) -> Result<Value, JsErr> {
    let mut r = crate::http::Request::get(url).timeout(timeout_ms);
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let res = crate::http::send(r).await?;
    if !res.ok() {
        return Err(JsErr::http(res.status));
    }
    Ok(res.json()?)
}

pub fn f(v: Option<&Value>) -> f64 {
    super::jsjson::to_number(v)
}

// ---- JSON.stringify with ECMAScript number text.
// prefs_jsjson::num_to_string takes Rust's shortest digits, which round an exact tie (x = ...8125 with 17 digits) upwards, while
// Number::toString takes the even digit (10.4643096923828125 -> "10.464309692382812"). Only 16..17 digit values can tie.

/// Number::toString of ECMAScript
pub fn num_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x == 0.0 {
        return "0".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if x.fract() == 0.0 && x.abs() < 1e15 {
        return format!("{}", x as i64);
    }
    let s = format!("{:e}", x.abs());
    let (mant, exp) = s.split_once('e').unwrap();
    let mut e: i32 = exp.parse().unwrap();
    let mut digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len();
    if k >= 16 {
        let ex = format!("{:.60e}", x.abs());
        let (m2, e2) = ex.split_once('e').unwrap();
        let d2: String = m2.chars().filter(|c| *c != '.').collect();
        if &d2[k..k + 1] == "5" && d2[k + 1..].bytes().all(|b| b == b'0') {
            let lo = &d2[..k];
            let hi_even = digits.as_bytes()[k - 1] % 2 == 0;
            if !hi_even && (lo.as_bytes()[k - 1] - b'0') % 2 == 0 {
                digits = lo.to_string();
                e = e2.parse().unwrap();
            }
        }
    }
    let k = digits.len() as i32;
    let n = e + 1;
    let body = if k <= n && n <= 21 {
        format!("{}{}", digits, "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{}", "0".repeat((-n) as usize), digits)
    } else {
        let e1 = n - 1;
        let sign = if e1 < 0 { '-' } else { '+' };
        if k == 1 { format!("{}e{}{}", digits, sign, e1.abs()) } else { format!("{}.{}e{}{}", &digits[..1], &digits[1..], sign, e1.abs()) }
    };
    if x < 0.0 { format!("-{}", body) } else { body }
}

fn escape(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || k.len() > 10 || !k.bytes().all(|b| b.is_ascii_digit()) || (k.len() > 1 && k.starts_with('0')) {
        return None;
    }
    k.parse::<u64>().ok().filter(|n| *n < 4294967295).map(|n| n as u32)
}

fn write(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            out.push_str(&if f.is_finite() { num_to_string(f) } else { "null".into() })
        }
        Value::String(s) => escape(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(out, x);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            // integer-like keys come first in ascending order, like a JS object
            let mut idx: Vec<(u32, &String, &Value)> = vec![];
            let mut rest: Vec<(&String, &Value)> = vec![];
            for (k, x) in m {
                match array_index(k) {
                    Some(i) => idx.push((i, k, x)),
                    None => rest.push((k, x)),
                }
            }
            idx.sort_by_key(|t| t.0);
            for (i, (k, x)) in idx.into_iter().map(|(_, k, x)| (k, x)).chain(rest).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                escape(out, k);
                out.push(':');
                write(out, x);
            }
            out.push('}');
        }
    }
}

/// JSON.stringify(v)
pub fn stringify(v: &Value) -> String {
    let mut s = String::new();
    write(&mut s, v);
    s
}
