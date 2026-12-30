//! Port of research-snapshot.cjs: `normalizeSnapshot` keeps only the result list (symbols, plain values), never candles, keys or raw responses.
//! The error texts are localized in JS and passed in (`msgs`); `local_off_min` is the machine's UTC offset for a zone-less `createdAt`.
use serde_json::{Map, Value};

#[path = "fin_common.rs"]
mod fin;
use fin::*;

fn name_ok(s: &str) -> bool {
    pattern_ok(s, |c| c.is_ascii_alphabetic(), |c| c.is_ascii_alphanumeric(), 60)
}
fn secret_like(k: &str) -> bool {
    let l = k.to_ascii_lowercase();
    ["key", "secret", "token", "password", "contact", "email"].iter().any(|w| l.contains(w))
}

/// `exchange`: /^[A-Z0-9_ -]{1,24}$/.test(row.exchange) tests String(value), and the value itself (not the text) is kept
fn exchange_of(v: Option<&Value>, symbol: &str) -> Value {
    let t = js_string(v);
    let n = t.chars().count();
    if (1..=24).contains(&n) && t.chars().all(|c| upper_digit(c) || c == '_' || c == ' ' || c == '-') {
        return v.cloned().unwrap_or(Value::Null);
    }
    sv(if symbol.starts_with(|c: char| c.is_ascii_digit()) { "KRX" } else { "US" })
}

/// `now_ms` stands for `new Date()`; the proxy passes Date.now().
pub fn normalize_snapshot(input: &Value, msgs: &Msgs, local_off_min: i64, now_ms: i64) -> Result<Value, String> {
    let rows_in = match g(input, "rows").and_then(|r| r.as_array()) {
        Some(r) if !r.is_empty() && r.len() <= 2000 => r,
        _ => return Err(m(msgs, "en103.main.snapshot.range")),
    };
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows_in {
        let symbol = str_or_empty(g(row, "symbol")).to_uppercase();
        if !pattern_ok(&symbol, upper_digit, |c| upper_digit(c) || c == '.' || c == '-', 23) {
            return Err(m(msgs, "en103.main.snapshot.check"));
        }
        if !seen.insert(symbol.clone()) {
            continue;
        }
        let mut values = Map::new();
        if let Some(o) = g(row, "values").and_then(|v| v.as_object()) {
            for (k, v) in o.iter().take(900) {
                if !name_ok(k) || secret_like(k) {
                    continue;
                }
                match v {
                    Value::Number(n) if n.as_f64().map_or(false, |f| f.is_finite()) => {
                        values.insert(k.clone(), v.clone());
                    }
                    Value::Bool(_) => {
                        values.insert(k.clone(), v.clone());
                    }
                    Value::String(s) => {
                        values.insert(k.clone(), sv(&slice_utf16(s, 200)));
                    }
                    _ => {}
                }
            }
        }
        let name = if truthy(g(row, "name")) { js_string(g(row, "name")) } else { symbol.clone() };
        let mut o = Map::new();
        o.insert("symbol".into(), sv(&symbol));
        o.insert("name".into(), sv(&slice_utf16(&name, 160)));
        o.insert("exchange".into(), exchange_of(g(row, "exchange"), &symbol));
        o.insert("values".into(), Value::Object(values));
        rows.push(Value::Object(o));
    }
    let name = if truthy(g(input, "name")) { js_string(g(input, "name")) } else { m(msgs, "en103.main.snapshot.name") };
    let created = g(input, "createdAt").and_then(|c| c.as_str()).filter(|c| {
        let b = c.as_bytes();
        b.len() > 10 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && c[..10].bytes().enumerate().all(|(i, x)| i == 4 || i == 7 || x.is_ascii_digit()) && date_parse(c, local_off_min).is_some()
    });
    let created_at = created.and_then(|c| date_parse(c, local_off_min)).map(|ms| iso(ms as i64)).unwrap_or_else(|| iso(now_ms));
    let mut fields: Vec<String> = Vec::new();
    if let Some(list) = g(input, "fields").and_then(|f| f.as_array()) {
        let mut distinct: Vec<&Value> = Vec::new();
        for f in list {
            if !distinct.iter().any(|d| *d == f) {
                distinct.push(f);
            }
        }
        fields = distinct.into_iter().filter_map(|f| f.as_str()).filter(|s| name_ok(s)).take(40).map(String::from).collect();
    }
    let mut snap = Map::new();
    snap.insert("version".into(), Value::from(1));
    snap.insert("name".into(), sv(&slice_utf16(&name, 100)));
    snap.insert("createdAt".into(), sv(&created_at));
    snap.insert("fields".into(), Value::Array(fields.iter().map(|s| sv(s)).collect()));
    snap.insert("rows".into(), Value::Array(rows));
    let snap = Value::Object(snap);
    if fin::jsjson::stringify(&snap).len() > 8 * 1024 * 1024 {
        return Err(m(msgs, "en103.main.snapshot.big"));
    }
    Ok(snap)
}

/// `msgs_json`: {key: localized text}
pub fn msgs(json: &str) -> Msgs {
    msgs_from(json)
}
