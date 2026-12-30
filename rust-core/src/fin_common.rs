//! Helpers shared by the financial / news / COT ports (fmp_*, sec_*, dart_data, financial_*, research_snapshot, stock_news, cftc_cot).
//! Included with `#[path = "fin_common.rs"] mod fin;` from each module (not a feature of its own), so every module compiles its own copy.
//! It holds what the .cjs files get for free from JavaScript: truthiness, `String()` / `Number()` conversions, Date.parse / toISOString,
//! gzip JSON files (zlib.gzipSync of JSON.stringify), a promise-chain queue and the "same job in flight is shared" map.
#![allow(dead_code)]
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[path = "logs_jsjson.rs"]
pub mod jsjson;
#[allow(unused_imports)]
pub use jsjson::{js_number, slice_utf16};

// ---------------------------------------------------------------- messages (localized in JS, passed in per call)
pub type Msgs = HashMap<String, String>;

pub fn msgs_from(json: &str) -> Msgs {
    serde_json::from_str::<Map<String, Value>>(json).map(|m| m.into_iter().filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string()))).collect()).unwrap_or_default()
}
/// Text of a translation key; the key itself when the proxy did not pass it (visible in tests, never silent).
pub fn m(msgs: &Msgs, key: &str) -> String {
    msgs.get(key).cloned().unwrap_or_else(|| key.to_string())
}
/// Replaces `{name}` placeholders like main-locale `t(key, values)`; unknown names stay.
pub fn fill(text: &str, vals: &[(&str, &str)]) -> String {
    let mut out = text.to_string();
    for (k, v) in vals {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

// ---------------------------------------------------------------- JS value semantics
pub fn g<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_object().and_then(|o| o.get(k))
}
pub fn gp<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(|v| g(v, k))
}
pub fn at<'a>(v: Option<&'a Value>, i: usize) -> Option<&'a Value> {
    v.and_then(|v| v.as_array()).and_then(|a| a.get(i))
}
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map_or(false, |f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}
/// `a || b || ... || null`
pub fn first_truthy(vs: &[Option<&Value>]) -> Value {
    for v in vs {
        if truthy(*v) {
            return v.unwrap().clone();
        }
    }
    Value::Null
}
/// typeof v === 'number' && Number.isFinite(v)
pub fn num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}
pub fn fval(f: f64) -> Value {
    serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
}
pub fn nv(o: Option<f64>) -> Value {
    o.map(fval).unwrap_or(Value::Null)
}
pub fn sv(s: &str) -> Value {
    Value::String(s.to_string())
}
/// `{...base, k: v}` for each extra; `None` removes the key (an `undefined` value is dropped by JSON.stringify). A non-object base spreads to {}.
pub fn spread(base: Option<&Value>, extras: Vec<(&str, Option<Value>)>) -> Value {
    let mut o = match base {
        Some(Value::Object(o)) => o.clone(),
        _ => Map::new(),
    };
    for (k, v) in extras {
        match v {
            Some(v) => {
                o.insert(k.to_string(), v);
            }
            None => {
                o.shift_remove(k);
            }
        }
    }
    Value::Object(o)
}

/// String.prototype.trim (JS WhiteSpace + LineTerminator; differs from Rust at U+0085 and U+FEFF)
pub fn js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(js_ws)
}

/// String(v) for JSON values
pub fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => js_number(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(Some(x)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}
/// `String(v||'')`
pub fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { js_string(v) } else { String::new() }
}

/// Number(string)
pub fn js_str_to_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    for (p, radix) in [("0x", 16), ("0X", 16), ("0b", 2), ("0B", 2), ("0o", 8), ("0O", 8)] {
        if let Some(rest) = t.strip_prefix(p) {
            return if !rest.is_empty() && rest.chars().all(|c| c.is_digit(radix)) { u128::from_str_radix(rest, radix).map(|v| v as f64).unwrap_or(f64::INFINITY) } else { f64::NAN };
        }
    }
    let (neg, body) = match t.as_bytes()[0] {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    if body == "Infinity" {
        return if neg { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    let b = body.as_bytes();
    let (mut i, mut digits) = (0, 0);
    while i < b.len() && b[i].is_ascii_digit() { i += 1; digits += 1; }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() { i += 1; digits += 1; }
    }
    if digits == 0 {
        return f64::NAN;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') { i += 1; }
        let s0 = i;
        while i < b.len() && b[i].is_ascii_digit() { i += 1; }
        if i == s0 {
            return f64::NAN;
        }
    }
    if i != b.len() {
        return f64::NAN;
    }
    let v = body.parse::<f64>().unwrap_or(f64::NAN);
    if neg { -v } else { v }
}
/// Number(v) for JSON values (what `Number(row.field)` gives)
pub fn js_to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => *b as i32 as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_str_to_number(s),
        Some(Value::Array(a)) if a.is_empty() => 0.0,
        Some(Value::Array(a)) if a.len() == 1 => js_to_number(Some(&Value::String(js_string(Some(&a[0]))))),
        Some(_) => f64::NAN,
    }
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

/// Regex-free class check used for the ticker patterns: first char in `first`, 0..=max more chars in `rest`.
pub fn pattern_ok(s: &str, first: impl Fn(char) -> bool, rest: impl Fn(char) -> bool, max_rest: usize) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if first(c) => {}
        _ => return false,
    }
    let mut n = 0;
    for c in it {
        n += 1;
        if n > max_rest || !rest(c) {
            return false;
        }
    }
    true
}
pub fn upper_digit(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

// ---------------------------------------------------------------- time
/// Date.now(); same `PENNY_FIXED_NOW_MS` freeze as `mkt_util::now_ms` (the market contract test runs on a fixed day).
pub fn now_ms() -> i64 {
    if let Some(n) = std::env::var("PENNY_FIXED_NOW_MS").ok().and_then(|v| v.parse::<f64>().ok()) {
        return n as i64;
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}
/// Date#toISOString (years 0..9999)
pub fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000)
}
pub fn ymd(ms: i64) -> String {
    iso(ms)[..10].to_string()
}
fn digits(s: &str, n: usize) -> Option<i64> {
    (s.len() == n && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().unwrap())
}
/// `date(s)` of sec-financials: `YYYY-MM-DD` -> ms of Date.parse(s + 'T00:00:00Z') (NaN when V8 would say Invalid Date: month 1-12, day 1-31, longer months roll over).
pub fn date_ms(s: &str) -> f64 {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return f64::NAN;
    }
    match (digits(&s[0..4], 4), digits(&s[5..7], 2), digits(&s[8..10], 2)) {
        (Some(y), Some(m), Some(d)) if (1..=12).contains(&m) && (1..=31).contains(&d) => (days_from_civil(y, m, d) * 86_400_000) as f64,
        _ => f64::NAN,
    }
}

/// Date.parse for what the feeds and API fields carry: ISO 8601 (date, date-time, offsets) and RFC 2822 (with or without weekday).
/// Strings with no zone are local time like V8; `local_off_min` is the machine's offset east of UTC (the JS proxy passes it).
pub fn date_parse(s: &str, local_off_min: i64) -> Option<f64> {
    let s = js_trim(s);
    parse_iso(s, local_off_min).or_else(|| parse_rfc2822(s, local_off_min))
}
fn parse_iso(s: &str, local: i64) -> Option<f64> {
    let b = s.as_bytes();
    if b.len() < 4 {
        return None;
    }
    let y = digits(s.get(0..4)?, 4)?;
    let (mut mo, mut d) = (1, 1);
    let mut i = 4;
    if i < b.len() && b[i] == b'-' {
        mo = digits(s.get(i + 1..i + 3)?, 2)?;
        i += 3;
        if i < b.len() && b[i] == b'-' {
            d = digits(s.get(i + 1..i + 3)?, 2)?;
            i += 3;
        }
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let day_ms = days_from_civil(y, mo, d) * 86_400_000;
    if i == b.len() {
        return Some(day_ms as f64);
    }
    if b[i] != b'T' && b[i] != b' ' {
        return None;
    }
    i += 1;
    let h = digits(s.get(i..i + 2)?, 2)?;
    if b.get(i + 2) != Some(&b':') {
        return None;
    }
    let mi = digits(s.get(i + 3..i + 5)?, 2)?;
    i += 5;
    let (mut sec, mut ms) = (0, 0);
    if i < b.len() && b[i] == b':' {
        sec = digits(s.get(i + 1..i + 3)?, 2)?;
        i += 3;
        if i < b.len() && (b[i] == b'.' || b[i] == b',') {
            let st = i + 1;
            let mut e = st;
            while e < b.len() && b[e].is_ascii_digit() { e += 1; }
            if e == st { return None; }
            let frac = format!("{:0<3}", &s[st..e.min(st + 3).max(st)]);
            ms = frac[..3].parse::<i64>().ok()?;
            i = e;
        }
    }
    if h > 24 || mi > 59 || sec > 59 || (h == 24 && (mi != 0 || sec != 0 || ms != 0)) {
        return None;
    }
    let off = if i == b.len() {
        local
    } else if &s[i..] == "Z" || &s[i..] == "z" {
        0
    } else if matches!(b[i], b'+' | b'-') {
        let sign = if b[i] == b'-' { -1 } else { 1 };
        let rest = &s[i + 1..];
        let (hh, mm) = match rest.len() {
            5 if rest.as_bytes()[2] == b':' => (digits(&rest[0..2], 2)?, digits(&rest[3..5], 2)?),
            4 => (digits(&rest[0..2], 2)?, digits(&rest[2..4], 2)?),
            _ => return None,
        };
        sign * (hh * 60 + mm)
    } else {
        return None;
    };
    Some((day_ms + h * 3_600_000 + mi * 60_000 + sec * 1000 + ms - off * 60_000) as f64)
}
fn parse_rfc2822(s: &str, local: i64) -> Option<f64> {
    let toks: Vec<&str> = s.split(|c: char| c == ' ' || c == ',' || c == '\t').filter(|t| !t.is_empty()).collect();
    let mut i = 0;
    let months = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let days = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    if toks.get(i).map_or(false, |t| t.len() >= 3 && days.contains(&t[..3].to_ascii_lowercase().as_str()) && t.bytes().all(|b| b.is_ascii_alphabetic())) {
        i += 1;
    }
    let d: i64 = toks.get(i)?.parse().ok().filter(|d| (1..=31).contains(d))?;
    let mon = toks.get(i + 1)?;
    let mo = months.iter().position(|x| mon.len() >= 3 && mon.get(..3).map_or(false, |p| p.eq_ignore_ascii_case(x)))? as i64 + 1;
    let ys = toks.get(i + 2)?;
    let mut y: i64 = ys.parse().ok()?;
    if ys.len() == 2 { y += if y < 50 { 2000 } else { 1900 }; } else if ys.len() != 4 { return None; }
    i += 3;
    let (mut h, mut mi, mut sec) = (0, 0, 0);
    if let Some(t) = toks.get(i).filter(|t| t.contains(':')) {
        let p: Vec<&str> = t.split(':').collect();
        h = p.first()?.parse().ok()?;
        mi = p.get(1)?.parse().ok()?;
        if let Some(x) = p.get(2) { sec = x.parse().ok()?; }
        if p.len() > 3 || h > 23 || mi > 59 || sec > 59 { return None; }
        i += 1;
    }
    let off = match toks.get(i) {
        None => local,
        Some(z) => {
            let zl = z.to_ascii_uppercase();
            match zl.as_str() {
                "GMT" | "UT" | "UTC" | "Z" => 0,
                "EST" => -300, "EDT" => -240, "CST" => -360, "CDT" => -300, "MST" => -420, "MDT" => -360, "PST" => -480, "PDT" => -420,
                _ if (zl.starts_with('+') || zl.starts_with('-')) => {
                    let sign = if zl.starts_with('-') { -1 } else { 1 };
                    let r = zl[1..].replace(':', "");
                    if r.len() != 4 { return None; }
                    sign * (digits(&r[0..2], 2)? * 60 + digits(&r[2..4], 2)?)
                }
                _ => return None,
            }
        }
    };
    Some((days_from_civil(y, mo, d) * 86_400_000 + h * 3_600_000 + mi * 60_000 + sec * 1000 - off * 60_000) as f64)
}

// ---------------------------------------------------------------- files
/// JSON.parse(zlib.gunzipSync(fs.readFileSync(f))), null on any failure
pub fn gz_read_json(p: &Path) -> Option<Value> {
    let bytes = std::fs::read(p).ok()?;
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(&bytes[..]).read_to_end(&mut out).ok()?;
    serde_json::from_slice(&out).ok()
}
pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).expect("gzip");
    e.finish().expect("gzip")
}
fn tmp_name(p: &Path) -> std::path::PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(".tmp");
    s.into()
}
/// write `<file>.tmp` then rename, like the .cjs `write` helpers
pub fn write_replace(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let t = tmp_name(p);
    std::fs::write(&t, bytes)?;
    std::fs::rename(&t, p)
}
pub fn gz_write_json(p: &Path, v: &Value) -> std::io::Result<()> {
    write_replace(p, &gzip(jsjson::stringify(v).as_bytes()))
}

// ---------------------------------------------------------------- network
/// The text a rejected fetch carries in Node: "fetch failed" (undici) or the abort message of AbortSignal.timeout.
pub fn net_error(e: &anyhow::Error) -> String {
    let text = e.to_string();
    if text.starts_with("replay:") {
        return text;
    }
    if e.chain().any(|c| c.downcast_ref::<reqwest::Error>().map_or(false, |r| r.is_timeout())) {
        return "The operation was aborted due to timeout".into();
    }
    "fetch failed".into()
}
pub async fn fetch(req: crate::http::Request) -> Result<crate::http::Response, String> {
    crate::http::send(req).await.map_err(|e| net_error(&e))
}
/// `await r.json()`: V8's SyntaxError text cannot be reproduced exactly; the first line (empty body) and the "Unexpected token" shape are.
pub fn json_body(r: &crate::http::Response) -> Result<Value, String> {
    serde_json::from_slice(&r.body).map_err(|e| {
        let text = r.text();
        if js_trim(&text).is_empty() {
            return "Unexpected end of JSON input".to_string();
        }
        let bad = text.lines().nth(e.line().saturating_sub(1)).and_then(|l| l.chars().nth(e.column().saturating_sub(1))).unwrap_or('?');
        let shown: String = text.chars().take(40).collect();
        format!("Unexpected token '{bad}', \"{shown}\" is not valid JSON")
    })
}
/// `.replace(/apikey=[^&\s]+/gi, mask)`
pub fn mask_param(text: &str, name: &str, mask: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let pat = format!("{}=", name.to_ascii_lowercase());
    let (mut out, mut at) = (String::new(), 0);
    while let Some(p) = lower[at..].find(&pat) {
        let start = at + p;
        let vs = start + pat.len();
        let end = text[vs..].find(|c: char| c == '&' || js_ws(c)).map_or(text.len(), |e| vs + e);
        out.push_str(&text[at..start]);
        if end > vs {
            out.push_str(mask);
            at = end;
        } else {
            out.push_str(&text[start..vs]);
            at = vs;
        }
    }
    out.push_str(&text[at..]);
    out
}

// ---------------------------------------------------------------- queue / jobs
/// A promise chain: one request at a time, in arrival order (tokio's mutex is fair). The guard holds `next_at`, the earliest start of the next request.
pub struct Queue(pub tokio::sync::Mutex<i64>);
impl Default for Queue {
    fn default() -> Self {
        Queue(tokio::sync::Mutex::new(0))
    }
}
pub async fn sleep_until(next_at: i64) {
    let wait = next_at - now_ms();
    if wait > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
    }
}

pub type JobResult = Result<Value, String>;
/// The `jobs` Map of the .cjs services: callers asking for a key while its job runs get that job's result.
#[derive(Default)]
pub struct Jobs(Mutex<HashMap<String, Arc<tokio::sync::OnceCell<JobResult>>>>);
impl Jobs {
    pub async fn run<F: Future<Output = JobResult>>(&self, key: &str, job: F) -> JobResult {
        let cell = self.0.lock().unwrap().entry(key.to_string()).or_default().clone();
        let r = cell.get_or_init(|| job).await.clone();
        let mut map = self.0.lock().unwrap();
        if map.get(key).map_or(false, |c| Arc::ptr_eq(c, &cell)) {
            map.remove(key);
        }
        r
    }
    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    /// `idle()`: wait until every running job is done, then until the queue is free
    pub async fn idle(&self, q: Option<&Queue>) {
        while self.len() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        if let Some(q) = q {
            drop(q.0.lock().await);
        }
    }
}

/// lastSuccess / lastError / cooldown state read by `status()`
#[derive(Default)]
pub struct Meta {
    pub last_success: Option<i64>,
    pub last_error: String,
    pub cooldown_until: i64,
}
impl Meta {
    pub fn json(&self) -> Value {
        let mut o = Map::new();
        o.insert("lastSuccess".into(), self.last_success.map(|v| Value::from(v)).unwrap_or(Value::Null));
        o.insert("lastError".into(), sv(&self.last_error));
        o.insert("cooldownUntil".into(), Value::from(self.cooldown_until));
        Value::Object(o)
    }
}
