//! Port of crypto-backend.cjs: symbol / interval checks, the Upbit and Binance candle parsing, the per-(symbol, interval)
//! bar store with its "holes" logic (merge, links, cache decisions), URL building and the markets / quotes mappings.
//! Kept in the proxy: the serialized 180 ms request queue (timers), the in-flight dedupe, the gz files, the IPC handlers.
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "stage2_util.rs"]
mod util;

use util::tok;

pub const INTERVALS: [&str; 10] = ["1m", "3m", "5m", "15m", "30m", "1h", "4h", "1d", "1W", "1mo"];
pub fn step_of(i: &str) -> f64 {
    match i {
        "1m" => 60.0, "3m" => 180.0, "5m" => 300.0, "15m" => 900.0, "30m" => 1800.0, "1h" => 3600.0, "4h" => 14400.0,
        "1d" => 86400.0, "1W" => 604800.0, _ => 2678400.0,
    }
}

pub fn provider_of(symbol: &str) -> &'static str {
    if symbol.starts_with("KRW-") { "upbit" } else { "binance" }
}

fn alnum(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// /^(KRW-[A-Z0-9]{1,20}|[A-Z0-9]{1,20}USDT)$/ and the interval list
pub fn validate(symbol: &str, interval: &str) -> Result<(), String> {
    let ok = match symbol.strip_prefix("KRW-") {
        Some(r) if alnum(r, 1, 20) => true,
        _ => symbol.strip_suffix("USDT").map(|r| alnum(r, 1, 20)).unwrap_or(false),
    };
    if !ok {
        return Err(tok("ui.6cef625ef4c1"));
    }
    if !INTERVALS.contains(&interval) {
        return Err(tok("ui.a185c03cbddb"));
    }
    Ok(())
}

#[derive(Clone)]
struct Bar {
    time: f64,
    raw: Value,
}

/// r[i] of a parsed JSON row (array element, string character, object member)
fn idx(r: &Value, i: usize) -> Option<Value> {
    match r {
        Value::Array(a) => a.get(i).cloned(),
        Value::String(s) => s.encode_utf16().nth(i).map(|u| Value::String(String::from_utf16_lossy(&[u]))),
        Value::Object(m) => m.get(&i.to_string()).cloned(),
        _ => None,
    }
}

fn null_read(r: &Value, prop: &str) -> Result<(), String> {
    if r.is_null() {
        return Err(format!("Cannot read properties of null (reading '{}')", prop));
    }
    Ok(())
}

/// parse(payload, provider): validated, de-duplicated by time, oldest first. Err = the message (token or plain text).
pub fn parse(payload: &Value, provider: &str) -> Result<Vec<Value>, String> {
    let arr = match payload { Value::Array(a) => a, _ => return Err(tok("ui.d0617630b5cb")) };
    let mut bars: Vec<[f64; 6]> = Vec::with_capacity(arr.len());
    for r in arr {
        if provider == "upbit" {
            null_read(r, "candle_date_time_utc")?;
            let t = match js::get(r, "candle_date_time_utc") { Some(v) => js::to_js_string(v), None => "undefined".into() };
            let n = |k: &str| js::to_number(js::get(r, k));
            // V8 accepts "2025-01-01Z" (a date with a zone letter); the shared parser wants a time part
            let full = if t.len() == 10 && t.as_bytes()[4] == b'-' { format!("{}T00:00:00Z", t) } else { format!("{}Z", t) };
            bars.push([util::parse_date(&full) / 1000.0, n("opening_price"), n("high_price"), n("low_price"), n("trade_price"), n("candle_acc_trade_volume")]);
        } else {
            null_read(r, "0")?;
            let n = |i: usize| match idx(r, i) { Some(v) => js::to_number(Some(&v)), None => f64::NAN };
            bars.push([n(0) / 1000.0, n(1), n(2), n(3), n(4), n(5)]);
        }
    }
    let bad = bars.iter().any(|b| {
        let [t, o, h, l, c, v] = *b;
        !(t.is_finite() && t.fract() == 0.0 && t.abs() <= 9007199254740991.0) || t <= 0.0
            || ![o, h, l, c, v].iter().all(|x| x.is_finite())
            || o.min(h).min(l).min(c) <= 0.0 || h < o.max(c) || l > o.min(c) || h < l || v < 0.0
    });
    if bad {
        return Err(tok("ui.ea938abfae99"));
    }
    let mut pos: HashMap<u64, usize> = HashMap::new();
    let mut out: Vec<[f64; 6]> = Vec::new();
    for b in bars {
        match pos.get(&b[0].to_bits()) { Some(&i) => out[i] = b, None => { pos.insert(b[0].to_bits(), out.len()); out.push(b); } }
    }
    out.sort_by(|a, b| a[0].partial_cmp(&b[0]).unwrap());
    Ok(out.into_iter().map(|b| json!({"time": js::num(b[0]), "open": js::num(b[1]), "high": js::num(b[2]), "low": js::num(b[3]), "close": js::num(b[4]), "volume": js::num(b[5])})).collect())
}

fn time_of(v: &Value) -> Option<f64> {
    match v.get("time") { Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()), _ => None }
}

fn stored(v: &Value) -> Vec<Bar> {
    let a = match v { Value::Array(a) => a, _ => return vec![] };
    let mut out = Vec::with_capacity(a.len());
    for b in a {
        let ok_close = matches!(b.get("close"), Some(Value::Number(n)) if n.as_f64().map(|x| x.is_finite()).unwrap_or(false));
        match (time_of(b), ok_close) { (Some(t), true) => out.push(Bar { time: t, raw: b.clone() }), _ => return vec![] }
    }
    out
}

struct Entry {
    bars: Vec<Bar>,
    at: f64,
    links: HashSet<u64>,
}

#[derive(Default)]
pub struct Core {
    entries: HashMap<String, Entry>,
    order: Vec<String>,
}

fn key_bits(t: f64) -> u64 { (if t == 0.0 { 0.0 } else { t }).to_bits() }

fn arr(list: &[Bar]) -> Value { Value::Array(list.iter().map(|b| b.raw.clone()).collect()) }

fn tail(list: Vec<Bar>, n: f64) -> Vec<Bar> {
    let n = n.trunc().max(0.0) as usize;
    let skip = list.len().saturating_sub(n);
    list.into_iter().skip(skip).collect()
}

impl Core {
    pub fn has(&self, key: &str) -> bool { self.entries.contains_key(key) }
    /// text = the decoded file ("[]" when there is none); unreadable or malformed content is an empty list
    pub fn load(&mut self, key: &str, text: &str) {
        let bars = serde_json::from_str::<Value>(text).map(|v| stored(&v)).unwrap_or_default();
        self.entries.insert(key.to_string(), Entry { bars, at: 0.0, links: HashSet::new() });
        self.order.push(key.to_string());
        if self.entries.len() > 120 {
            let old = self.order.remove(0);
            self.entries.remove(&old);
        }
    }
    fn available(&self, key: &str, anchor: f64, limit: f64) -> Vec<Bar> {
        let e = &self.entries[key];
        tail(e.bars.iter().filter(|b| b.time < anchor).cloned().collect(), limit)
    }
    pub fn available_json(&self, key: &str, anchor: f64, limit: f64) -> Value { arr(&self.available(key, anchor, limit)) }
    pub fn snapshot(&self, key: &str) -> String { js::stringify(&arr(&self.entries[key].bars), 0) }

    /// What to do for one bars() call: Ok({"result": {...}}) is final, Ok({"fetch": {"url": ..}}) needs the network.
    #[allow(clippy::too_many_arguments)]
    pub fn plan(&self, key: &str, symbol: &str, interval: &str, count: f64, limit: f64, has_before: bool, before: f64, anchor: f64, no_cache: bool, cache_only: bool, now: f64) -> Result<Value, String> {
        let e = &self.entries[key];
        let provider = provider_of(symbol);
        if cache_only {
            let count = count.clamp(1.0, 5000.0);
            if (e.bars.len() as f64) < count {
                return Err(tok("ui.c804cc0549f5"));
            }
            return Ok(json!({"result": {"bars": arr(&tail(e.bars.clone(), count)), "stored": true, "mock": false, "source": provider}}));
        }
        let avail = self.available(key, anchor, limit);
        let step = step_of(interval);
        let hole = |a: f64, b: f64| b - a > step * 1.5 && !e.links.contains(&key_bits(a));
        let joined = || {
            for i in 1..avail.len() {
                if hole(avail[i - 1].time, avail[i].time) { return false; }
            }
            if has_before && !avail.is_empty() && e.bars.iter().any(|b| b.time == anchor) && hole(avail.last().unwrap().time, anchor) { return false; }
            if !has_before && !avail.is_empty() && now / 1000.0 - avail.last().unwrap().time > step * limit { return false; }
            true
        };
        if !no_cache && !avail.is_empty() && joined() {
            return Ok(json!({"result": {"bars": arr(&avail), "cached": true, "hasMore": true, "refreshing": !has_before && now - e.at >= 5000.0}}));
        }
        // a URL that cannot be built (invalid `before`) is a failure of the fetch task: stale cached bars may still be served
        Ok(match bars_url(provider, symbol, interval, limit, has_before, before) {
            Ok(url) => json!({"fetch": {"url": url}}),
            Err(e) => json!({"fetch": {"error": e}}),
        })
    }

    /// Merges one fetched page. Returns {"bars": rows, "hasMore": .., "cached": false}.
    pub fn apply(&mut self, key: &str, payload: &Value, provider: &str, has_before: bool, limit: f64, now: f64) -> Result<Value, String> {
        let rows = parse(payload, provider)?;
        let e = self.entries.get_mut(key).unwrap();
        if e.links.len() > 60000 { e.links.clear(); }
        let times: Vec<f64> = rows.iter().map(|r| time_of(r).unwrap()).collect();
        for i in 1..times.len() { e.links.insert(key_bits(times[i - 1])); }
        if has_before { if let Some(t) = times.last() { e.links.insert(key_bits(*t)); } }
        let mut pos: HashMap<u64, usize> = e.bars.iter().enumerate().map(|(i, b)| (key_bits(b.time), i)).collect();
        for (r, t) in rows.iter().zip(&times) {
            let b = Bar { time: *t, raw: r.clone() };
            match pos.get(&key_bits(*t)) { Some(&i) => e.bars[i] = b, None => { pos.insert(key_bits(*t), e.bars.len()); e.bars.push(b); } }
        }
        e.bars.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap());
        if e.bars.len() > 15000 { let cut = e.bars.len() - 15000; e.bars.drain(..cut); }
        if !has_before { e.at = now; }
        let n = rows.len();
        Ok(json!({"bars": rows, "hasMore": (n as f64) == limit, "cached": false}))
    }
}

fn upbit_route(interval: &str) -> String {
    match interval {
        "1d" => "days".into(), "1W" => "weeks".into(), "1mo" => "months".into(),
        "1h" => "minutes/60".into(), "4h" => "minutes/240".into(),
        i => format!("minutes/{}", i.trim_end_matches(|c: char| !c.is_ascii_digit())),
    }
}

fn bars_url(provider: &str, symbol: &str, interval: &str, limit: f64, has_before: bool, before: f64) -> Result<String, String> {
    if provider == "upbit" {
        let mut q = vec![("market", symbol.to_string()), ("count", js::num_to_string(limit))];
        if has_before {
            q.push(("to", util::iso(before * 1000.0).ok_or("Invalid time value")?));
        }
        Ok(format!("https://api.upbit.com/v1/candles/{}?{}", upbit_route(interval), crate::http::query(&q)))
    } else {
        let iv = match interval { "1W" => "1w", "1mo" => "1M", i => i };
        let mut q = vec![("symbol", symbol.to_string()), ("interval", iv.to_string()), ("limit", js::num_to_string(limit))];
        if has_before {
            q.push(("endTime", js::num_to_string((before * 1000.0).floor() - 1.0)));
        }
        Ok(format!("https://data-api.binance.vision/api/v3/klines?{}", crate::http::query(&q)))
    }
}

fn s_of(v: Option<&Value>) -> String { v.map(js::to_js_string).unwrap_or_else(|| "undefined".into()) }

pub fn upbit_markets(rows: &Value) -> Result<Value, String> {
    let a = rows.as_array().ok_or("rows.filter is not a function")?;
    let mut out = vec![];
    for r in a {
        let m = match js::get(r, "market") {
            Some(Value::String(m)) => m,
            _ => return Err("Cannot read properties of undefined (reading 'startsWith')".into()),
        };
        if m.starts_with("KRW-") {
            out.push(json!({"symbol": m, "name": format!("{} · {}", s_of(js::get(r, "korean_name")), s_of(js::get(r, "english_name"))), "market": "CRYPTO", "exchange": "UPBIT", "currency": "KRW"}));
        }
    }
    Ok(Value::Array(out))
}

pub fn binance_markets(data: &Value) -> Result<Value, String> {
    let a = js::get(data, "symbols").and_then(|v| v.as_array()).ok_or("data.symbols.filter is not a function")?;
    let mut out = vec![];
    for s in a {
        if s.is_null() { return Err("Cannot read properties of null (reading 'quoteAsset')".into()); }
        if js::is_str(js::get(s, "quoteAsset"), "USDT") && js::is_str(js::get(s, "status"), "TRADING") && js::truthy(js::get(s, "isSpotTradingAllowed")) {
            let mut m = Map::new();
            if let Some(v) = js::get(s, "symbol") { m.insert("symbol".into(), v.clone()); }
            m.insert("name".into(), Value::String(format!("{} / USDT", s_of(js::get(s, "baseAsset")))));
            m.insert("market".into(), "CRYPTO".into());
            m.insert("exchange".into(), "BINANCE".into());
            m.insert("currency".into(), "USDT".into());
            out.push(Value::Object(m));
        }
    }
    Ok(Value::Array(out))
}

fn date_iso(v: Option<&Value>) -> Result<String, String> {
    let ms = match v {
        Some(Value::String(s)) => util::parse_date(s),
        other => js::to_number(other),
    };
    util::iso(ms).ok_or_else(|| "Invalid time value".to_string())
}

fn put(m: &mut Map<String, Value>, k: &str, v: Option<&Value>) {
    if let Some(v) = v { m.insert(k.into(), v.clone()); }
}

pub fn quotes_url(provider: &str, symbols: &[String]) -> String {
    if provider == "upbit" {
        format!("https://api.upbit.com/v1/ticker?{}", crate::http::query(&[("markets", symbols.join(","))]))
    } else {
        let list = Value::Array(symbols.iter().map(|s| Value::String(s.clone())).collect());
        format!("https://data-api.binance.vision/api/v3/ticker/24hr?{}", crate::http::query(&[("symbols", js::stringify(&list, 0))]))
    }
}

pub fn quotes_rows(provider: &str, rows: &Value) -> Result<Value, String> {
    let a = rows.as_array().ok_or("is not iterable")?;
    let mut out = vec![];
    for r in a {
        null_read(r, if provider == "upbit" { "market" } else { "symbol" })?;
        let mut m = Map::new();
        if provider == "upbit" {
            put(&mut m, "symbol", js::get(r, "market"));
            m.insert("lastPrice".into(), js::num(js::to_number(js::get(r, "trade_price"))));
            m.insert("previousClose".into(), js::num(js::to_number(js::get(r, "prev_closing_price"))));
            m.insert("timestamp".into(), Value::String(date_iso(js::get(r, "timestamp"))?));
        } else {
            put(&mut m, "symbol", js::get(r, "symbol"));
            m.insert("lastPrice".into(), js::num(js::to_number(js::get(r, "lastPrice"))));
            m.insert("previousClose".into(), js::num(js::to_number(js::get(r, "openPrice"))));
            m.insert("timestamp".into(), Value::String(date_iso(js::get(r, "closeTime"))?));
            m.insert("changeBasis".into(), "rolling-24h".into());
        }
        out.push(Value::Object(m));
    }
    Ok(Value::Array(out))
}

/// One GET of the proxy's request queue: Ok((status, body text)).
pub async fn get(url: &str, timeout_ms: u64) -> anyhow::Result<(u16, String)> {
    let r = crate::http::send(crate::http::Request::get(url).timeout(timeout_ms)).await?;
    Ok((r.status, r.text()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates() {
        assert!(validate("BTCUSDT", "1h").is_ok());
        assert!(validate("KRW-BTC", "1mo").is_ok());
        assert!(validate("USDT", "1h").is_err());
        assert!(validate("KRW-BTC", "2h").is_err());
    }
}
