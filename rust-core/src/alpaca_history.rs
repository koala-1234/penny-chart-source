//! Port of alpaca-history.cjs, the parts that are not orchestration: one Alpaca bars request (URL, headers, body parsing),
//! the bar -> candle / rollup-row / chart-bar mappings, the backfill coverage percentage and the "which task next" choice.
//! Kept in the proxy: the credentials (Electron safeStorage), the request queue with its pacing (injected now / sleep), the
//! task state object the UI reads and every mutation of it, the HistoryStore calls, timers and the state file.
use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

use crate::http;

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "stage2_util.rs"]
mod util;

const DATA: &str = "https://data.alpaca.markets/v2/stocks/";
const FORWARD_MS: f64 = 60.0 * 60_000.0;
const HOT_FORWARD_MS: f64 = 5.0 * 60_000.0;

/// What `fetch` + `res.json().catch(()=>({}))` gave: the status and the parsed body ({} when it was not JSON).
pub struct Reply {
    pub status: u16,
    pub json: Value,
}

/// One request of the bars endpoint. `params` override / extend `{feed:'sip', adjustment:'all'}` keeping that key order.
pub async fn request(key_id: &str, secret: &str, symbol: &str, params: &Map<String, Value>, timeout_ms: u64) -> Result<Reply> {
    let mut q: Vec<(String, String)> = vec![("feed".into(), "sip".into()), ("adjustment".into(), "all".into())];
    for (k, v) in params {
        let s = js::to_js_string(v);
        match q.iter_mut().find(|(n, _)| n == k) {
            Some(e) => e.1 = s,
            None => q.push((k.clone(), s)),
        }
    }
    let refs: Vec<(&str, String)> = q.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let url = format!("{}{}/bars?{}", DATA, util::encode_uri_component(symbol), http::query(&refs));
    let res = http::send(http::Request::get(url).header("APCA-API-KEY-ID", key_id).header("APCA-API-SECRET-KEY", secret).header("accept", "application/json").timeout(timeout_ms)).await?;
    let json = res.json().unwrap_or_else(|_| json!({}));
    Ok(Reply { status: res.status, json })
}

fn s(v: Option<&Value>) -> String {
    v.map(js::to_js_string).unwrap_or_else(|| "undefined".into())
}

fn bar_time(b: &Value) -> Result<f64> {
    match js::get(b, "t") {
        Some(Value::String(t)) => Ok(util::parse_date(t)),
        _ => Ok(f64::NAN),
    }
}

fn bars_of(v: &Value) -> &[Value] {
    v.as_array().map(|a| a.as_slice()).unwrap_or(&[])
}

/// toCandles(): Toss labels minute candles by their closing minute, Alpaca by the opening minute (+60 s).
pub fn to_candles(bars: &Value) -> Result<Value> {
    let mut out = Vec::new();
    for b in bars_of(bars) {
        let t = util::iso(bar_time(b)? + 60_000.0).ok_or_else(|| anyhow!("Invalid time value"))?;
        out.push(json!({"timestamp": t, "openPrice": s(js::get(b, "o")), "highPrice": s(js::get(b, "h")), "lowPrice": s(js::get(b, "l")), "closePrice": s(js::get(b, "c")), "volume": s(js::get(b, "v")), "currency": "USD"}));
    }
    Ok(Value::Array(out))
}

/// daily candles of dailyCandles(): the bar's own `t` is the timestamp
pub fn daily_rows(bars: &Value) -> Value {
    Value::Array(bars_of(bars).iter().map(|b| json!({"timestamp": js::get(b, "t").cloned().unwrap_or(Value::Null), "openPrice": s(js::get(b, "o")), "highPrice": s(js::get(b, "h")), "lowPrice": s(js::get(b, "l")), "closePrice": s(js::get(b, "c")), "volume": s(js::get(b, "v")), "currency": "USD"})).collect())
}

/// [t seconds (UTC open), o, h, l, c, v] rows for HistoryStore.mergeRollupBars
pub fn rollup_rows(bars: &Value) -> Result<Value> {
    let pick = |b: &Value, k: &str| js::get(b, k).cloned().unwrap_or(Value::Null);
    let mut out = Vec::new();
    for b in bars_of(bars) {
        out.push(json!([js::num(bar_time(b)? / 1000.0), pick(b, "o"), pick(b, "h"), pick(b, "l"), pick(b, "c"), pick(b, "v")]));
    }
    Ok(Value::Array(out))
}

/// readRemote()'s bar mapping: chart bars sorted by time
pub fn chart_bars(bars: &Value) -> Result<Value> {
    let pick = |b: &Value, k: &str| js::get(b, k).cloned().unwrap_or(Value::Null);
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for b in bars_of(bars) {
        let t = bar_time(b)? / 1000.0;
        rows.push((t, json!({"time": js::num(t), "open": pick(b, "o"), "high": pick(b, "h"), "low": pick(b, "l"), "close": pick(b, "c"), "volume": pick(b, "v")})));
    }
    // sort((a,b)=>a.time-b.time): stable; NaN differences compare as equal in JS engines' merge sort only by luck, so NaN times are not expected
    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(Value::Array(rows.into_iter().map(|r| r.1).collect()))
}

fn n(v: Option<&Value>) -> f64 {
    js::to_number(v)
}

fn status_is(t: &Value, k: &str, want: &str) -> bool {
    js::is_str(js::get(t, k), want)
}

fn date_of(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::String(x)) => util::parse_date(x),
        _ => f64::NAN,
    }
}

fn fraction(done: bool, cursor: Option<&Value>, start: Option<&Value>, end: f64) -> f64 {
    if done {
        return 1.0;
    }
    let span = end - date_of(start);
    if span > 0.0 && js::truthy(cursor) {
        f64::max(0.0, f64::min(1.0, (end - date_of(cursor)) / span))
    } else {
        0.0
    }
}

/// coverage(): percent over both phases (minute window and deep summary); 100 only when every task is complete
pub fn coverage(tasks: &[Value], now: f64) -> f64 {
    if tasks.is_empty() {
        return 0.0;
    }
    let end = now;
    let mut sum = 0.0;
    for t in tasks {
        if status_is(t, "status", "skipped") {
            continue;
        }
        let a = fraction(status_is(t, "status", "done"), js::get(t, "before"), js::get(t, "start"), end);
        let start_ms = date_of(js::get(t, "start"));
        let b = fraction(status_is(t, "deepStatus", "done"), js::get(t, "deepBefore"), js::get(t, "deepStart"), start_ms);
        sum += (a + b) / 2.0;
    }
    let complete = tasks.iter().all(|t| status_is(t, "status", "done") && status_is(t, "deepStatus", "done"));
    f64::min(if complete { 100.0 } else { 99.9 }, util::js_round(sum / tasks.len() as f64 * 1000.0) / 10.0)
}

fn symbol_of(t: &Value) -> String {
    js::get(t, "symbol").map(js::to_js_string).unwrap_or_default()
}

fn needs_forward(t: &Value, now: f64, priority: &HashSet<String>) -> bool {
    if status_is(t, "status", "skipped") || (js::is_num(js::get(t, "pages"), 0.0) && status_is(t, "status", "pending")) {
        return false;
    }
    let fa = js::get(t, "forwardAt");
    let at = if js::truthy(fa) { n(fa) } else { 0.0 };
    now - at >= if priority.contains(&symbol_of(t)) { HOT_FORWARD_MS } else { FORWARD_MS }
}

pub struct Pick {
    pub index: Option<usize>,
    pub mode: &'static str,
    pub deep_turn: f64,
    pub turn: f64,
}

/// next(): index of the task to work on and the mode ('forward' | 'back' | 'deep'). `deep_turn` / `turn` are the counters the
/// JS object keeps; the updated values come back.
pub fn next_pick(tasks: &[Value], priority: &HashSet<String>, now: f64, mut deep_turn: f64, mut turn: f64) -> Pick {
    let least = |l: &[usize]| l.iter().cloned().reduce(|a, b| if n(js::get(&tasks[b], "pages")) < n(js::get(&tasks[a], "pages")) { b } else { a });
    let fwd_at = |i: usize| {
        let fa = js::get(&tasks[i], "forwardAt");
        if js::truthy(fa) { n(fa) } else { 0.0 }
    };
    let stalest = |l: &[usize]| l.iter().cloned().reduce(|a, b| if fwd_at(b) < fwd_at(a) { b } else { a });
    let idx = |f: &dyn Fn(&Value) -> bool| -> Vec<usize> { (0..tasks.len()).filter(|i| f(&tasks[*i])).collect() };
    let is_hot = |t: &Value| priority.contains(&symbol_of(t));
    let hot = idx(&|t| is_hot(t));
    let hot_forward: Vec<usize> = hot.iter().cloned().filter(|i| needs_forward(&tasks[*i], now, priority)).collect();
    if !hot_forward.is_empty() {
        return Pick { index: stalest(&hot_forward), mode: "forward", deep_turn, turn };
    }
    let hot_back: Vec<usize> = hot.iter().cloned().filter(|i| status_is(&tasks[*i], "status", "pending")).collect();
    if !hot_back.is_empty() {
        return Pick { index: least(&hot_back), mode: "back", deep_turn, turn };
    }
    let hot_deep: Vec<usize> = hot.iter().cloned().filter(|i| status_is(&tasks[*i], "deepStatus", "pending") && status_is(&tasks[*i], "status", "done")).collect();
    deep_turn += 1.0;
    if !hot_deep.is_empty() && deep_turn % 3.0 == 0.0 {
        return Pick { index: Some(hot_deep[0]), mode: "deep", deep_turn, turn };
    }
    let pending = idx(&|t| status_is(t, "status", "pending"));
    let forward = idx(&|t| needs_forward(t, now, priority));
    turn += 1.0;
    if !pending.is_empty() && (forward.is_empty() || turn % 5.0 != 0.0) {
        return Pick { index: least(&pending), mode: "back", deep_turn, turn };
    }
    if !forward.is_empty() {
        return Pick { index: stalest(&forward), mode: "forward", deep_turn, turn };
    }
    let deep = idx(&|t| status_is(t, "deepStatus", "pending") && !status_is(t, "status", "pending") && !status_is(t, "status", "skipped"));
    if !deep.is_empty() {
        let hd = deep.iter().cloned().find(|i| is_hot(&tasks[*i]));
        return Pick { index: Some(hd.unwrap_or(deep[0])), mode: "deep", deep_turn, turn };
    }
    Pick { index: None, mode: "", deep_turn, turn }
}
