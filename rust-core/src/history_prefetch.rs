//! Port of the checkable part of history-prefetch.cjs: the start() argument rules (symbol list, interval, page budget).
//! The run loop only calls the injected `request` and sleeps, so it stays in the proxy.
#[path = "prefs_jsjson.rs"]
mod js;

/// `symbols`: already String()-ed by the caller (JS `String(s)` is not reproducible from JSON). Some(list) when the request
/// is acceptable: 1..=600 distinct symbols of [0-9A-Z.-]{1,20}, interval 1m|1d, pages 1|7|10|25|100.
pub fn validate(symbols: &[String], interval: &str, pages: f64) -> Option<Vec<String>> {
    let mut list: Vec<String> = Vec::new();
    for s in symbols {
        let u = js::trim(s).to_uppercase();
        if !list.contains(&u) {
            list.push(u);
        }
    }
    let ok_symbol = |s: &String| {
        let n = s.chars().count();
        (1..=20).contains(&n) && s.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase() || b == b'.' || b == b'-')
    };
    if list.is_empty() || list.len() > 600 || !list.iter().all(ok_symbol) || !matches!(interval, "1m" | "1d") || ![1.0, 7.0, 10.0, 25.0, 100.0].contains(&pages) {
        return None;
    }
    Some(list)
}
