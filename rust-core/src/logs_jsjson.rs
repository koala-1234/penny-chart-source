//! Shared helper of error_log.rs and bundle_files.rs (included with #[path], not a feature of its own):
//! JSON text exactly as JavaScript's JSON.parse / JSON.stringify produce it, so files written by Rust are byte-equal to the ones the
//! .cjs modules wrote. Differences that matter for bytes: numbers print like Number#toString (1.0 -> 1, 1e21 -> 1e+21, -0 -> 0),
//! integer-like keys come first in ascending order (JS property order), strings are escaped like JSON.stringify.
use serde_json::Value;

pub fn parse(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

/// Number#toString for finite values, "null" otherwise (what JSON.stringify prints for NaN/Infinity).
pub fn js_number(f: f64) -> String {
    if !f.is_finite() { return "null".into(); }
    if f == 0.0 { return "0".into(); }
    let sci = format!("{:e}", f.abs()); // shortest round-trip digits, e.g. 1.2345e-7
    let (mant, exp) = sci.split_once('e').unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().unwrap() + 1;
    let mut s = String::new();
    if f < 0.0 { s.push('-'); }
    if k <= n && n <= 21 {
        s.push_str(&digits);
        for _ in 0..(n - k) { s.push('0'); }
    } else if 0 < n && n <= 21 {
        s.push_str(&digits[..n as usize]);
        s.push('.');
        s.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        s.push_str("0.");
        for _ in 0..(-n) { s.push('0'); }
        s.push_str(&digits);
    } else {
        let e = n - 1;
        s.push_str(&digits[..1]);
        if k > 1 { s.push('.'); s.push_str(&digits[1..]); }
        s.push('e');
        s.push(if e < 0 { '-' } else { '+' });
        s.push_str(&e.abs().to_string());
    }
    s
}

/// Canonical array index ("0", "17", not "01", below 2^32-1): JS lists these before all other keys.
fn index_key(k: &str) -> Option<u32> {
    if k.is_empty() || k.len() > 10 || (k.len() > 1 && k.starts_with('0')) || !k.bytes().all(|b| b.is_ascii_digit()) { return None; }
    k.parse::<u64>().ok().filter(|v| *v < 4294967295).map(|v| v as u32)
}

fn write(v: &Value, out: &mut String, indent: Option<usize>, depth: usize) {
    let nl = |out: &mut String, d: usize| { if let Some(n) = indent { out.push('\n'); for _ in 0..(n * d) { out.push(' '); } } };
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&js_number(n.as_f64().unwrap_or(f64::NAN))),
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap()),
        Value::Array(a) => {
            if a.is_empty() { out.push_str("[]"); return; }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 { out.push(','); }
                nl(out, depth + 1);
                write(x, out, indent, depth + 1);
            }
            nl(out, depth);
            out.push(']');
        }
        Value::Object(m) => {
            if m.is_empty() { out.push_str("{}"); return; }
            let mut idx: Vec<(u32, &String, &Value)> = Vec::new();
            let mut rest: Vec<(&String, &Value)> = Vec::new();
            for (k, x) in m.iter() { match index_key(k) { Some(i) => idx.push((i, k, x)), None => rest.push((k, x)) } }
            idx.sort_by_key(|t| t.0);
            out.push('{');
            let mut first = true;
            for (k, x) in idx.into_iter().map(|t| (t.1, t.2)).chain(rest) {
                if !first { out.push(','); }
                first = false;
                nl(out, depth + 1);
                out.push_str(&serde_json::to_string(k).unwrap());
                out.push(':');
                if indent.is_some() { out.push(' '); }
                write(x, out, indent, depth + 1);
            }
            nl(out, depth);
            out.push('}');
        }
    }
}

pub fn stringify(v: &Value) -> String { let mut s = String::new(); write(v, &mut s, None, 0); s }
#[allow(dead_code)]
pub fn stringify_pretty(v: &Value) -> String { let mut s = String::new(); write(v, &mut s, Some(2), 0); s }

/// `s.slice(0, n)` in UTF-16 units. A cut through a surrogate pair drops the half (Rust strings cannot hold a lone surrogate).
#[allow(dead_code)]
pub fn slice_utf16(s: &str, n: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in s.chars() {
        units += c.len_utf16();
        if units > n { break; }
        out.push(c);
    }
    out
}
