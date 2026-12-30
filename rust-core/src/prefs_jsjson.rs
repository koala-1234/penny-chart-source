//! JavaScript-compatible JSON and value helpers shared by layout_store, app_preferences and history_location
//! (each `#[path]`-includes this file, so no edit of lib.rs is needed). The JS originals write files with
//! JSON.stringify and compare values with JS rules; serde_json differs in number text ("1.0" vs "1"), key
//! order (integer-like keys come first in JS) and truthiness/coercion, so those are reproduced here.
#![allow(dead_code)]
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};

/// Number::toString of ECMAScript.
pub fn num_to_string(x: f64) -> String {
    if x.is_nan() { return "NaN".into(); }
    if x == 0.0 { return "0".into(); }
    if x.is_infinite() { return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() }; }
    if x.fract() == 0.0 && x.abs() < 1e15 { return format!("{}", x as i64); }
    let s = format!("{:e}", x.abs());
    let (mant, exp) = s.split_once('e').unwrap();
    let mut e: i32 = exp.parse().unwrap();
    let mut digits: String = mant.chars().filter(|c| *c != '.').collect();
    // Rust's shortest digits round an exact 17-digit tie upwards; Number::toString takes the even one
    // (10.4643096923828125 -> "10.464309692382812"), same fix as mkt_util::num_to_string
    let k = digits.len();
    if k >= 16 {
        let ex = format!("{:.60e}", x.abs());
        let (m2, e2) = ex.split_once('e').unwrap();
        let d2: String = m2.chars().filter(|c| *c != '.').collect();
        if &d2[k..k + 1] == "5" && d2[k + 1..].bytes().all(|b| b == b'0') {
            let lo = &d2[..k];
            if digits.as_bytes()[k - 1] % 2 != 0 && (lo.as_bytes()[k - 1] - b'0') % 2 == 0 {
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

fn is_array_index(k: &str) -> Option<u32> {
    if k.is_empty() || k.len() > 10 || !k.bytes().all(|b| b.is_ascii_digit()) || (k.len() > 1 && k.starts_with('0')) { return None; }
    let n: u64 = k.parse().ok()?;
    if n < 4294967295 { Some(n as u32) } else { None }
}

/// Where the JSON text goes: a String, or a byte counter (the 8 MB size check needs only the length).
pub trait Sink { fn put(&mut self, s: &str); fn ch(&mut self, c: char); }
impl Sink for String { fn put(&mut self, s: &str) { self.push_str(s); } fn ch(&mut self, c: char) { self.push(c); } }
pub struct Counter(pub usize);
impl Sink for Counter { fn put(&mut self, s: &str) { self.0 += s.len(); } fn ch(&mut self, c: char) { self.0 += c.len_utf8(); } }

fn escape<O: Sink>(out: &mut O, s: &str) {
    out.ch('"');
    let mut plain = 0;
    for (i, c) in s.char_indices() {
        let esc: Option<&str> = match c { '"' => Some("\\\""), '\\' => Some("\\\\"), '\u{8}' => Some("\\b"), '\u{c}' => Some("\\f"), '\n' => Some("\\n"), '\r' => Some("\\r"), '\t' => Some("\\t"), _ => None };
        if esc.is_some() || (c as u32) < 0x20 {
            out.put(&s[plain..i]); plain = i + c.len_utf8();
            match esc { Some(e) => out.put(e), None => out.put(&format!("\\u{:04x}", c as u32)) }
        }
    }
    out.put(&s[plain..]);
    out.ch('"');
}

fn has_index_key(m: &Map<String, Value>) -> bool { m.keys().any(|k| is_array_index(k).is_some()) }

fn ordered(m: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut idx: Vec<(u32, &String, &Value)> = Vec::new();
    let mut rest: Vec<(&String, &Value)> = Vec::new();
    for (k, v) in m { match is_array_index(k) { Some(i) => idx.push((i, k, v)), None => rest.push((k, v)) } }
    idx.sort_by_key(|t| t.0);
    idx.into_iter().map(|(_, k, v)| (k, v)).chain(rest).collect()
}

fn write<O: Sink>(out: &mut O, v: &Value, indent: usize, depth: usize) {
    let nl = |out: &mut O, d: usize| { if indent > 0 { out.ch('\n'); for _ in 0..indent * d { out.ch(' '); } } };
    match v {
        Value::Null => out.put("null"),
        Value::Bool(b) => out.put(if *b { "true" } else { "false" }),
        Value::Number(n) => { let f = n.as_f64().unwrap_or(f64::NAN); if f.is_finite() { out.put(&num_to_string(f)); } else { out.put("null"); } }
        Value::String(s) => escape(out, s),
        Value::Array(a) => {
            if a.is_empty() { out.put("[]"); return; }
            out.ch('[');
            for (i, x) in a.iter().enumerate() { if i > 0 { out.ch(','); } nl(out, depth + 1); write(out, x, indent, depth + 1); }
            nl(out, depth); out.ch(']');
        }
        Value::Object(m) => {
            if m.is_empty() { out.put("{}"); return; }
            out.ch('{');
            let item = |out: &mut O, i: usize, k: &String, x: &Value| {
                if i > 0 { out.ch(','); }
                nl(out, depth + 1); escape(out, k); out.ch(':'); if indent > 0 { out.ch(' '); }
                write(out, x, indent, depth + 1);
            };
            if has_index_key(m) { for (i, (k, x)) in ordered(m).into_iter().enumerate() { item(out, i, k, x); } }
            else { for (i, (k, x)) in m.iter().enumerate() { item(out, i, k, x); } }
            nl(out, depth); out.ch('}');
        }
    }
}

/// JSON.stringify(v) (indent 0) or JSON.stringify(v, null, indent).
pub fn stringify(v: &Value, indent: usize) -> String { let mut s = String::new(); write(&mut s, v, indent, 0); s }
/// Buffer.byteLength(JSON.stringify(v)) without building the text.
pub fn stringify_len(v: &Value) -> usize { let mut c = Counter(0); write(&mut c, v, 0, 0); c.0 }

pub fn is_js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}') || ('\u{2000}'..='\u{200a}').contains(&c)
}
pub fn trim(s: &str) -> &str { s.trim_matches(is_js_ws) }

/// s.slice(0, max) counted in UTF-16 units; a cut through a surrogate pair becomes U+FFFD (Rust strings cannot hold a lone surrogate).
pub fn slice_utf16(s: &str, max: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    if u.len() <= max { return s.to_string(); }
    String::from_utf16_lossy(&u[..max])
}

pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => { let f = n.as_f64().unwrap_or(0.0); f != 0.0 && !f.is_nan() }
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// String(v) for a parsed JSON value.
pub fn to_js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => num_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { to_js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

fn str_to_number(s: &str) -> f64 {
    let t = trim(s);
    if t.is_empty() { return 0.0; }
    match t { "Infinity" | "+Infinity" => return f64::INFINITY, "-Infinity" => return f64::NEG_INFINITY, _ => {} }
    let radix = |p: &[&str], r: u32| -> Option<f64> {
        for q in p { if let Some(rest) = t.strip_prefix(q) { if rest.is_empty() { return Some(f64::NAN); } return Some(rest.chars().try_fold(0f64, |a, c| c.to_digit(r).map(|d| a * r as f64 + d as f64)).unwrap_or(f64::NAN)); } }
        None
    };
    if let Some(n) = radix(&["0x", "0X"], 16).or_else(|| radix(&["0o", "0O"], 8)).or_else(|| radix(&["0b", "0B"], 2)) { return n; }
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') { i += 1; }
    let d0 = i; while i < b.len() && b[i].is_ascii_digit() { i += 1; }
    let mut nd = i - d0;
    if i < b.len() && b[i] == b'.' { i += 1; let f0 = i; while i < b.len() && b[i].is_ascii_digit() { i += 1; } nd += i - f0; }
    if nd == 0 { return f64::NAN; }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1; if i < b.len() && (b[i] == b'+' || b[i] == b'-') { i += 1; }
        let e0 = i; while i < b.len() && b[i].is_ascii_digit() { i += 1; }
        if i == e0 { return f64::NAN; }
    }
    if i != b.len() { return f64::NAN; }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// Number(v) for a parsed JSON value.
pub fn to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => if *b { 1.0 } else { 0.0 },
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => str_to_number(s),
        Some(a @ Value::Array(_)) => str_to_number(&to_js_string(a)),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// a === b. None is `undefined`. Objects and arrays are never identical here (they are separate parses).
pub fn strict_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Null), Some(Value::Null)) => true,
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x == y,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(Value::String(x)), Some(Value::String(y))) => x == y,
        _ => false,
    }
}

pub fn is_num(v: Option<&Value>, n: f64) -> bool { matches!(v, Some(Value::Number(x)) if x.as_f64() == Some(n)) }
pub fn is_str(v: Option<&Value>, s: &str) -> bool { matches!(v, Some(Value::String(x)) if x == s) }
/// v.key for any value (undefined unless an object).
pub fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> { v.as_object().and_then(|m| m.get(key)) }
pub fn num(n: f64) -> Value { serde_json::Number::from_f64(n).map(Value::Number).unwrap_or(Value::Null) }

static COUNTER: AtomicU64 = AtomicU64::new(0);
/// crypto.randomUUID() look-alike (v4 layout). Seeded from the OS through RandomState; ids are not secrets.
pub fn random_uuid() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut b = [0u8; 16];
    for i in 0..2 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        h.write_u64(t); h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed)); h.write_u32(std::process::id());
        b[i * 8..i * 8 + 8].copy_from_slice(&h.finish().to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40; b[8] = (b[8] & 0x3f) | 0x80;
    let h: Vec<String> = b.iter().map(|x| format!("{:02x}", x)).collect();
    format!("{}-{}-{}-{}-{}", h[0..4].concat(), h[4..6].concat(), h[6..8].concat(), h[8..10].concat(), h[10..16].concat())
}

/// new Date().toISOString()
pub fn iso_now() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let (secs, ms) = (d.as_secs() as i64, d.subsec_millis());
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719468; let era = z.div_euclid(146097); let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1; let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", year, month, day, rem / 3600, rem % 3600 / 60, rem % 60, ms)
}

/// fs.readFileSync(file, 'utf8') followed by JSON.parse; None when either fails.
pub fn read_json(file: &std::path::Path) -> Option<Value> {
    let b = std::fs::read(file).ok()?;
    serde_json::from_str(&String::from_utf8_lossy(&b)).ok()
}

/// writeFileSync(tmp) + renameSync(tmp, file)
pub fn write_atomic(file: &std::path::Path, tmp: &std::path::Path, text: &str) -> Result<(), String> {
    std::fs::write(tmp, text.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(tmp, file).map_err(|e| e.to_string())
}

#[cfg(test)]
mod num_tests {
    #[test]
    fn number_to_string_like_js() {
        assert_eq!(super::num_to_string(10.4643096923828125), "10.464309692382812");
        assert_eq!(super::num_to_string(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(super::num_to_string(1e21), "1e+21");
        assert_eq!(super::num_to_string(1.5e-7), "1.5e-7");
        assert_eq!(super::num_to_string(-123.456), "-123.456");
    }
}
