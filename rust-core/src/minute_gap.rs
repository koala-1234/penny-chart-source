//! Port of the calculations of minute-gap.cjs: where to start filling, one page's time statistics, how many symbols
//! are fully covered, the KOSPI-200 approximation, and the "symbol not on Toss" error test. The queue and the
//! fill loop (injected `fill` / `request` callbacks, timers, the state file the JS writes) stay in the proxy.
use serde_json::{json, Map, Value};

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "stage2_util.rs"]
mod util;

const DAY: f64 = 86_400_000.0;
pub const WINDOW: f64 = 61.0 * DAY;
const OVERLAP: f64 = 3_600_000.0;
const MISSING_AGE: f64 = DAY;

/// Number.isFinite() inputs arrive as None when the JS value was not a finite number.
pub fn since_for(through: Option<f64>, from: Option<f64>, now: f64) -> f64 {
    let floor = now - WINDOW;
    match from {
        Some(f) if f <= floor + DAY => match through {
            Some(t) => f64::max(t - OVERLAP, floor),
            None => floor,
        },
        _ => floor,
    }
}

/// timeOf(): number -> ms (seconds below 2e10), string -> Date.parse, anything else NaN
fn time_of(v: &Value) -> f64 {
    match v {
        Value::Number(n) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x < 2e10 { x * 1000.0 } else { x }
        }
        Value::String(s) => util::parse_date(s),
        _ => f64::NAN,
    }
}

/// One page of candle times (`candle.timestamp ?? candle.time`): [count of finite times, oldest, newest, how many are >= since];
/// None when the page holds no usable time.
pub fn page_stats(values: &[Value], since: f64) -> Option<[f64; 4]> {
    let times: Vec<f64> = values.iter().map(time_of).filter(|t| t.is_finite()).collect();
    if times.is_empty() {
        return None;
    }
    let oldest = times.iter().cloned().fold(f64::INFINITY, f64::min);
    let newest = times.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    Some([times.len() as f64, oldest, newest, times.iter().filter(|t| **t >= since).count() as f64])
}

fn num_at(m: &Map<String, Value>, k: &str) -> f64 {
    m.get(k).map(|v| js::to_number(Some(v))).unwrap_or(f64::NAN)
}

fn finite_at(m: &Map<String, Value>, k: &str) -> Option<f64> {
    match m.get(k) {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        _ => None,
    }
}

/// coverage(): symbols with the last two months filled without a hole and a recent `through`.
/// Returns (total, done) after dropping symbols that were not found on Toss within the last day.
pub fn coverage(symbols: &[String], from: &Map<String, Value>, through: &Map<String, Value>, missing: &Map<String, Value>, now: f64) -> (usize, usize) {
    let mut total = 0;
    let mut done = 0;
    for s in symbols {
        let miss = match missing.get(s) { Some(v) if js::truthy(Some(v)) => js::to_number(Some(v)), _ => 0.0 };
        if !(now - miss >= MISSING_AGE) {
            continue;
        }
        total += 1;
        if let (Some(f), Some(t)) = (finite_at(from, s), finite_at(through, s)) {
            if f <= now - WINDOW + DAY && t >= now - 4.0 * DAY {
                done += 1;
            }
        }
    }
    (total, done)
}

/// topByCap(): KOSPI common stocks (6 digits ending in 0) ranked by shares x close, top n.
pub fn top_by_cap(symbols: &[String], shares: &Map<String, Value>, close: &Map<String, Value>, n: f64) -> Vec<String> {
    let mut seen: Vec<&String> = Vec::new();
    let mut rows: Vec<(&String, f64)> = Vec::new();
    for s in symbols {
        if seen.contains(&s) {
            continue;
        }
        seen.push(s);
        let b = s.as_bytes();
        if !(b.len() == 6 && b[..5].iter().all(|c| c.is_ascii_digit()) && b[5] == b'0') {
            continue;
        }
        let c = num_at(shares, s) * num_at(close, s);
        if c.is_finite() && c > 0.0 {
            rows.push((s, c));
        }
    }
    rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    // slice(0, n): NaN -> 0, negative counts from the end, fractions truncate
    let len = rows.len() as f64;
    let end = if n.is_nan() { 0.0 } else { n.trunc() };
    let end = if end < 0.0 { f64::max(len + end, 0.0) } else { f64::min(end, len) } as usize;
    rows.into_iter().take(end).map(|(s, _)| s.clone()).collect()
}

/// /찾을 수 없|not.?found|unknown symbol|invalid symbol/i (ASCII-only case folding, like a non-unicode JS regex)
pub fn not_found(message: &str) -> bool {
    if message.contains("찾을 수 없") {
        return true;
    }
    let c: Vec<char> = message.chars().collect();
    let lower = |x: char| x.to_ascii_lowercase();
    let at = |i: usize, w: &str| w.chars().enumerate().all(|(k, ch)| c.get(i + k).map_or(false, |x| lower(*x) == ch));
    for i in 0..c.len() {
        if at(i, "unknown symbol") || at(i, "invalid symbol") || at(i, "notfound") {
            return true;
        }
        if at(i, "not") {
            if let Some(x) = c.get(i + 3) {
                if !matches!(*x, '\n' | '\r' | '\u{2028}' | '\u{2029}') && at(i + 4, "found") {
                    return true;
                }
            }
        }
    }
    false
}

pub fn coverage_json(symbols: &[String], from: &Map<String, Value>, through: &Map<String, Value>, missing: &Map<String, Value>, now: f64) -> Value {
    let (total, done) = coverage(symbols, from, through, missing, now);
    json!([total, done])
}
