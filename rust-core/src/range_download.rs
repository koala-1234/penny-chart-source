//! Port of RangeDownload.parse() from range-download.cjs: validates "symbols X from A to B as 1-minute / 30-minute bars".
//! The job (pins, Alpaca / Toss paging, the state the UI polls) stays in the proxy: it only calls injected objects.
//! Errors are returned as message parts (an `@key` part is a L10N key, anything else literal) because the JS builds
//! them as L(key) + number + L(key).
use serde_json::{json, Value};

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "stage2_util.rs"]
mod util;

const MAX_SYMBOLS: usize = 20;

fn err(parts: Value) -> Value {
    json!({ "err": parts })
}

/// `symbols`: the caller's list (array given, or the text split on /[\s,]+/), every item already String()-ed.
/// `interval`: None when it was not a string. `now`: the injected clock (ms).
pub fn parse(symbols: &[String], from: &str, to: &str, interval: Option<&str>, now: f64) -> Value {
    let mut list: Vec<String> = Vec::new();
    for s in symbols {
        let u = js::trim(s).to_uppercase();
        if !u.is_empty() && !list.contains(&u) {
            list.push(u);
        }
    }
    let ok_symbol = |s: &String| (1..=20).contains(&s.chars().count()) && s.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase() || b == b'.' || b == b'-');
    if list.is_empty() || list.len() > MAX_SYMBOLS || !list.iter().all(ok_symbol) {
        return err(json!(["@ui.89a2f02a1166", MAX_SYMBOLS, "@ui.5b452298accf"]));
    }
    let Some(interval) = interval.filter(|i| matches!(*i, "1m" | "30m")) else {
        return err(json!(["@ui.fe8bfd6e8fec"]));
    };
    let a = util::parse_date(&(js::slice_utf16(from, 10) + "T00:00:00Z"));
    let b = util::parse_date(&(js::slice_utf16(to, 10) + "T23:59:59Z"));
    if !a.is_finite() || !b.is_finite() || a >= b {
        return err(json!(["@ui.afa876153578"]));
    }
    if a < util::days_from_civil(2016, 1, 1) as f64 * 86_400_000.0 {
        return err(json!(["@ui.4bed9b704bf8"]));
    }
    let max_days = if interval == "1m" { 366.0 * 3.0 } else { 366.0 * 10.0 };
    if (b - a) / 86_400_000.0 > max_days {
        return err(json!([if interval == "1m" { "@ui.a083a48e2ad6" } else { "@ui.ec963484f688" }, "@ui.f2f276dbd7c2"]));
    }
    json!({"ok": {"symbols": list, "from": util::iso(a), "to": util::iso(f64::min(b, now)), "interval": interval}})
}
