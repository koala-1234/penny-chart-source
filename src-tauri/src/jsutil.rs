//! Small JS-semantics helpers for ported modules: UTF-16 lengths/slices (`s.length`, `s.slice(0,n)`) and `String(v)`.

/// `s.length` in UTF-16 code units.
pub fn len16(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.slice(0, n)` with n counted in UTF-16 code units. A surrogate pair cut in half is dropped
/// (JS would keep a lone high surrogate, which cannot exist in a Rust string).
pub fn slice16(s: &str, n: usize) -> String {
    let mut used = 0;
    let mut end = 0;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if used + w > n {
            break;
        }
        used += w;
        end = i + c.len_utf8();
    }
    s[..end].to_string()
}

/// JS number to string (`String(1)` = "1", `String(1.5)` = "1.5", `String(1e21)` = "1e+21").
pub fn js_num(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if f == 0.0 {
        return "0".into();
    }
    let a = f.abs();
    // JS Number::toString: plain notation only for 1e-6 <= |x| < 1e21 (String(1e-7) is "1e-7")
    if (1e-6..1e21).contains(&a) {
        // shortest round-trip, plain notation
        let s = format!("{f}");
        return s;
    }
    let s = format!("{f:e}"); // like 1e21 / 1.5e-8
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    format!("{m}e{}{}", if e >= 0 { "+" } else { "-" }, e.abs())
}

/// `String(v)` for JSON values.
pub fn js_string(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_i64().map(|i| i.to_string()).unwrap_or_else(|| js_num(n.as_f64().unwrap_or(f64::NAN))),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}
