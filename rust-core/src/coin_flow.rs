//! Port of the calculations of coin-flow.cjs: every response mapping and aggregation of the 코인 흐름 tab and the chart layers
//! (kline / candle rows, cumulative volume delta, Coinbase premium, public open interest of three venues, Coinalyze history sums,
//! funding averages, Hyperliquid spot delta, the Coinalyze market lists and the Hyperliquid token table) plus the HTTP call.
//! The functions take the RAW response texts (so NaN / null behave as they did inside one JS expression) and return point lists.
//! Kept in the proxy: the settings file and encrypted key, caches and in-flight jobs, the Coinalyze rate limiter (injected clock /
//! sleep), retries, series assembly and every localized text.
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[path = "prefs_jsjson.rs"]
mod js;

pub type R<T> = Result<T, String>;
const H: f64 = 3_600_000.0;
const QUOTE: [&str; 3] = ["USD", "USDC", "USDT"];
const PERP_QUOTE: [&str; 3] = ["USDT", "USD", "USDC"];
const VENUES: [&str; 6] = ["Binance", "Bybit", "OKX", "Hyperliquid", "Gate.io", "Deribit"];
pub const BAD_JSON: &str = "@@badjson";
pub const NOT_ARRAY: &str = "@@notarray";

fn parse_text(t: &str) -> R<Value> {
    serde_json::from_str(t).map_err(|_| BAD_JSON.to_string())
}

fn bits(t: f64) -> u64 { (if t == 0.0 { 0.0 } else { t }).to_bits() }

fn n(v: Option<&Value>) -> f64 { js::to_number(v) }

/// x.k (TypeError on null like JS)
fn at<'a>(v: &'a Value, k: &str) -> R<Option<&'a Value>> {
    if v.is_null() { return Err(format!("Cannot read properties of null (reading '{}')", k)); }
    Ok(js::get(v, k))
}

fn idx(r: &Value, i: usize) -> R<Option<Value>> {
    match r {
        Value::Null => Err(format!("Cannot read properties of null (reading '{}')", i)),
        Value::Array(a) => Ok(a.get(i).cloned()),
        Value::String(s) => Ok(s.encode_utf16().nth(i).map(|u| Value::String(String::from_utf16_lossy(&[u])))),
        Value::Object(m) => Ok(m.get(&i.to_string()).cloned()),
        _ => Ok(None),
    }
}

fn ni(r: &Value, i: usize) -> R<f64> { Ok(idx(r, i)?.map(|v| js::to_number(Some(&v))).unwrap_or(f64::NAN)) }

fn pts(list: &[(f64, f64)]) -> Value {
    Value::Array(list.iter().map(|(t, v)| json!({"t": js::num(*t), "v": js::num(*v)})).collect())
}

fn cvd(d: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut s = 0.0;
    d.iter().map(|(t, x)| { s += x; (*t, s) }).collect()
}

fn array_of(text: &str, msg: &str) -> R<Vec<Value>> {
    match parse_text(text)? { Value::Array(a) => Ok(a), _ => Err(msg.to_string()) }
}

struct K { t: f64, c: f64, q: f64, b: f64 }

/// `(await get(u)).map(k=>({t:+k[0]/div,c:+k[4],q:+k[7],b:+k[10]}))`
fn klines(text: &str, div: f64) -> R<Vec<K>> {
    klines_msg(text, div, "(intermediate value).map is not a function")
}

fn klines_msg(text: &str, div: f64, msg: &str) -> R<Vec<K>> {
    let a = array_of(text, msg)?;
    a.iter().map(|k| Ok(K { t: ni(k, 0)? / div, c: ni(k, 4)?, q: ni(k, 7)?, b: ni(k, 10)? })).collect()
}

fn close_map(text: Option<&str>, div: f64) -> HashMap<u64, f64> {
    text.and_then(|t| klines(t, div).ok()).map(|v| v.iter().map(|k| (bits(k.t), k.c)).collect()).unwrap_or_default()
}

/// binanceKlines + cvd: the CVD of one spot / futures series, delta = taker buy base volume * 2 - quote volume
pub fn bn_cvd(text: &str) -> R<Value> {
    let k = klines(text, 1.0)?;
    Ok(pts(&cvd(&k.iter().map(|x| (x.t, 2.0 * x.b - x.q)).collect::<Vec<_>>())))
}

/// the pages of Coinbase candles ([time, low, high, open, close, volume] rows) as (t, close), de-duplicated by t
fn cb_pages(pages: &[String], tmul: f64, msg: &str) -> R<Vec<(f64, f64)>> {
    let mut pos: HashMap<u64, usize> = HashMap::new();
    let mut out: Vec<(f64, f64)> = vec![];
    for p in pages {
        for r in array_of(p, msg)? {
            let row = (ni(&r, 0)? * tmul, ni(&r, 4)?);
            match pos.get(&bits(row.0)) { Some(&i) => out[i] = row, None => { pos.insert(bits(row.0), out.len()); out.push(row); } }
        }
    }
    Ok(out)
}

fn by_t(v: &mut [(f64, f64)]) { v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)); }

/// Coinbase minus Binance close, in percent, on the hours both have
pub fn premium(pages: &[String], spot: Option<&str>, since: f64) -> R<Value> {
    let mut cb = cb_pages(pages, 1000.0, "rows.map is not a function")?;
    cb.retain(|r| r.0 >= since);
    by_t(&mut cb);
    let m = close_map(spot, 1.0);
    Ok(pts(&cb.iter().filter_map(|(t, c)| m.get(&bits(*t)).map(|b| (*t, (c / b - 1.0) * 100.0))).collect::<Vec<_>>()))
}

fn rows_of(text: &str, msg: &str) -> R<Vec<Value>> { array_of(text, msg) }

fn oi_binance(text: &str) -> R<Vec<(f64, f64)>> {
    rows_of(text, "rows.map is not a function")?.iter().map(|r| Ok((n(at(r, "timestamp")?), n(at(r, "sumOpenInterestValue")?)))).collect()
}

fn oi_bybit(text: &str, close: &HashMap<u64, f64>) -> R<Vec<(f64, f64)>> {
    let v = parse_text(text)?;
    let list = match at(&v, "result")? {
        None | Some(Value::Null) => None,
        Some(res) => js::get(res, "list"),
    };
    let items: Vec<Value> = match list {
        Some(l) if js::truthy(Some(l)) => match l { Value::Array(a) => a.clone(), _ => return Err("(r.result?.list || []).map is not a function".into()) },
        _ => vec![],
    };
    items.iter().map(|x| {
        let t = n(at(x, "timestamp")?);
        let c = close.get(&bits(t)).copied().filter(|c| *c != 0.0 && !c.is_nan()).unwrap_or(f64::NAN);
        Ok((t, n(at(x, "openInterest")?) * c))
    }).collect()
}

fn oi_okx(pages: &[String]) -> R<Vec<(f64, f64)>> {
    let mut out = vec![];
    for p in pages {
        let v = parse_text(p)?;
        let d: Vec<Value> = match at(&v, "data")? {
            Some(dv) if js::truthy(Some(dv)) => match dv { Value::Array(a) => a.clone(), _ => return Err("d.map is not a function".into()) },
            _ => vec![],
        };
        for x in &d { out.push((ni(x, 0)?, ni(x, 3)?)); }
    }
    Ok(out)
}

/// Binance + Bybit + OKX open interest summed over the hours all present venues have. A part that failed (None) is left out.
pub fn public_oi(bn: Option<&str>, by: Option<&str>, okx: Option<&[String]>, spot: Option<&str>, since: f64) -> R<Value> {
    let close = close_map(spot, 1.0);
    let parts: Vec<(&str, Option<Vec<(f64, f64)>>)> = vec![
        ("Binance", bn.and_then(|t| oi_binance(t).ok())),
        ("Bybit", by.and_then(|t| oi_bybit(t, &close).ok())),
        ("OKX", okx.and_then(|p| oi_okx(p).ok())),
    ];
    let got: Vec<(&str, Vec<(f64, f64)>)> = parts.into_iter().filter_map(|(name, r)| r.filter(|r| !r.is_empty()).map(|r| (name, r))).collect();
    if got.is_empty() {
        return Err(js_tok("en103.main.coin.oiFail"));
    }
    let maps: Vec<HashMap<u64, f64>> = got.iter().map(|(_, rows)| {
        let mut m = HashMap::new();
        for (t, v) in rows { if v.is_finite() { m.insert(bits((t / H).floor() * H), *v); } }
        m
    }).collect();
    let mut times: Vec<f64> = maps[0].keys().map(|b| f64::from_bits(*b)).filter(|t| *t >= since && maps.iter().all(|m| m.contains_key(&bits(*t)))).collect();
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rows: Vec<(f64, f64)> = times.iter().map(|t| (*t, maps.iter().fold(0.0, |s, m| s + m[&bits(*t)]))).collect();
    Ok(json!({"rows": pts(&rows), "venues": got.iter().map(|g| g.0).collect::<Vec<_>>()}))
}

fn js_tok(key: &str) -> String { format!("@@{}", key) }

/// Binance funding history rows (8 hourly) in percent, from `since` on
pub fn funding_public(text: &str, since: f64) -> R<Value> {
    let rows = rows_of(text, "rows.map is not a function")?;
    let mut out = vec![];
    for r in &rows {
        let t = n(at(r, "fundingTime")?);
        let v = n(at(r, "fundingRate")?) * 100.0;
        if t >= since { out.push((t, v)); }
    }
    Ok(pts(&out))
}

/// Coinalyze history lists (one response text per request, each an array) joined into one list
fn lists(texts: &[String]) -> R<Vec<Value>> {
    let mut h = vec![];
    for t in texts {
        match parse_text(t)? { Value::Array(a) => h.extend(a), _ => return Err(NOT_ARRAY.into()) }
    }
    Ok(h)
}

fn history_of(l: &Value) -> R<Vec<Value>> {
    if l.is_null() { return Err("Cannot read properties of null (reading 'history')".into()); }
    match js::get(l, "history") {
        Some(v) if js::truthy(Some(v)) => match v { Value::Array(a) => Ok(a.clone()), _ => Err("(l.history || []).map is not a function".into()) },
        _ => Ok(vec![]),
    }
}

fn first_history(h: &[Value]) -> R<Vec<Value>> {
    match h.first() { None | Some(Value::Null) => Ok(vec![]), Some(f) => history_of(f) }
}

/// cumulative delta of the first Coinalyze series: (2 * buy volume - volume) * close
pub fn cz_cvd(texts: &[String], since: f64) -> R<Value> {
    let h = lists(texts)?;
    let mut d = vec![];
    for r in first_history(&h)? {
        let t = n(at(&r, "t")?) * 1000.0;
        if t >= since { d.push((t, (2.0 * n(at(&r, "bv")?) - n(at(&r, "v")?)) * n(at(&r, "c")?))); }
    }
    Ok(pts(&cvd(&d)))
}

/// per-bar delta of the first Coinalyze series (chart layers; t in seconds)
pub fn cz_flow(texts: &[String]) -> R<Value> {
    let h = lists(texts)?;
    let mut d = vec![];
    for r in first_history(&h)? {
        d.push((n(at(&r, "t")?), (2.0 * n(at(&r, "bv")?) - n(at(&r, "v")?)) * n(at(&r, "c")?)));
    }
    Ok(pts(&d))
}

/// sumBy / sumSec: the finite `field` of every history entry summed per time (t * mult), oldest first. `since` only for the tab.
fn sums(texts: &[String], field: &str, mult: f64, since: Option<f64>) -> R<Vec<(f64, f64)>> {
    let h = lists(texts)?;
    let mut pos: HashMap<u64, usize> = HashMap::new();
    let mut out: Vec<(f64, f64)> = vec![];
    for l in &h {
        for e in history_of(l)? {
            let t = n(at(&e, "t")?) * mult;
            if let Some(s) = since { if t < s { continue; } }
            if let Some(Value::Number(v)) = at(&e, field)? {
                let v = v.as_f64().unwrap_or(f64::NAN);
                if v.is_finite() {
                    match pos.get(&bits(t)) { Some(&i) => out[i].1 += v, None => { pos.insert(bits(t), out.len()); out.push((t, 0.0 + v)); } }
                }
            }
        }
    }
    by_t(&mut out);
    Ok(out)
}

pub fn sum(texts: &[String], field: &str, mult: f64, since: Option<f64>) -> R<Value> {
    Ok(pts(&sums(texts, field, mult, since)?))
}

/// funding rate averaged over the perpetuals that reported that time
pub fn funding_avg(texts: &[String], mult: f64, since: Option<f64>) -> R<Value> {
    let h = lists(texts)?;
    let mut count: HashMap<u64, f64> = HashMap::new();
    for l in &h {
        for x in history_of(l)? { *count.entry(bits(n(at(&x, "t")?) * mult)).or_insert(0.0) += 1.0; }
    }
    let s = sums(texts, "c", mult, since)?;
    Ok(pts(&s.iter().map(|(t, v)| (*t, v / count[&bits(*t)])).collect::<Vec<_>>()))
}

/// Hyperliquid candles -> estimated spot delta (close position in the range * dollar volume). mode "tab": cumulative, ms, from `since`;
/// mode "chart": per bar, seconds.
pub fn hl(text: &str, chart: bool, since: f64) -> R<Value> {
    let v = parse_text(text)?;
    let rows: Vec<Value> = if js::truthy(Some(&v)) { match v { Value::Array(a) => a, _ => return Err("(rows || []).map is not a function".into()) } } else { vec![] };
    let mut out = vec![];
    for k in &rows {
        let (o, c, hi, lo, vol) = (n(at(k, "o")?), n(at(k, "c")?), n(at(k, "h")?), n(at(k, "l")?), n(at(k, "v")?));
        let share = if hi > lo { ((c - lo) - (hi - c)) / (hi - lo) } else { let d = c - o; if d.is_nan() { f64::NAN } else if d > 0.0 { 1.0 } else if d < 0.0 { -1.0 } else { 0.0 } };
        let t = n(at(k, "t")?);
        let d = vol * c * share;
        if chart { if d.is_finite() { out.push((t / 1000.0, d)); } } else if t >= since && d.is_finite() { out.push((t, d)); }
    }
    Ok(pts(&if chart { out } else { cvd(&out) }))
}

/// chart layer: per-bar taker delta of Binance klines (t in seconds)
const CHART_MAP_MSG: &str = "(intermediate value)(intermediate value)(intermediate value).map is not a function";

pub fn chart_flow(text: &str) -> R<Value> {
    let k = klines_msg(text, 1000.0, CHART_MAP_MSG)?;
    Ok(pts(&k.iter().map(|x| (x.t, 2.0 * x.b - x.q)).collect::<Vec<_>>()))
}

/// chart layer: Coinbase minus Binance close in percent (both in seconds)
pub fn chart_premium(pages: &[String], bn: &str) -> R<Value> {
    let cb = cb_pages(pages, 1.0, "(intermediate value).map is not a function")?;
    let m: HashMap<u64, f64> = klines_msg(bn, 1000.0, CHART_MAP_MSG)?.iter().map(|k| (bits(k.t), k.c)).collect();
    let mut rows: Vec<(f64, f64)> = cb.into_iter().filter(|r| m.contains_key(&bits(r.0))).collect();
    by_t(&mut rows);
    Ok(pts(&rows.iter().map(|(t, c)| (*t, (c / m[&bits(*t)] - 1.0) * 100.0)).collect::<Vec<_>>()))
}

/// chart layer: Binance open interest history (t in seconds)
pub fn oi_chart(text: &str) -> R<Value> {
    let rows = rows_of(text, "rows.map is not a function")?;
    let mut out = vec![];
    for r in &rows { out.push((n(at(r, "timestamp")?) / 1000.0, n(at(r, "sumOpenInterestValue")?))); }
    Ok(pts(&out))
}

/// chart layer: Binance funding rate history in percent (t in seconds)
pub fn funding_chart(text: &str) -> R<Value> {
    let rows = rows_of(text, "rows.map is not a function")?;
    let mut out = vec![];
    for r in &rows { out.push(((n(at(r, "fundingTime")?) / 1000.0).floor(), n(at(r, "fundingRate")?) * 100.0)); }
    Ok(pts(&out))
}

fn quote_ok(x: &Value) -> R<bool> {
    let q = match at(x, "quote_asset")? { Some(v) => js::to_js_string(v), None => "undefined".into() };
    Ok(matches!(q.as_str(), "USD" | "USDT" | "USDC"))
}

fn str_idx(order: &[&str], v: Option<&Value>) -> i32 {
    match v { Some(Value::String(s)) => order.iter().position(|o| o == s).map(|i| i as i32).unwrap_or(-1), _ => -1 }
}

fn key_of(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::Number(x)) => Some(format!("n{}", bits(x.as_f64().unwrap_or(f64::NAN)))),
        Some(Value::String(s)) => Some(format!("s{}", s)),
        Some(Value::Bool(b)) => Some(format!("b{}", b)),
        Some(Value::Null) => Some("null".into()),
        _ => None,
    }
}

/// The Coinalyze market lists (exchanges, futures, spot) and the Hyperliquid token table, both kept parsed between calls.
#[derive(Default)]
pub struct Core {
    ex: Vec<Value>,
    fut: Value,
    spot: Value,
    /// binance, coinbase, hyperliquid exchange codes (None = undefined)
    code: [Option<Value>; 3],
    hl: Option<Value>,
}

fn find_code(ex: &[Value], pred: impl Fn(&str) -> bool) -> R<Option<Value>> {
    for e in ex {
        let name = match at(e, "name")? { Some(v) => js::to_js_string(v), None => "undefined".into() };
        if pred(&name) { return Ok(js::get(e, "code").cloned()); }
    }
    Ok(None)
}

fn arr_of<'a>(v: &'a Value, what: &str) -> R<&'a Vec<Value>> {
    v.as_array().ok_or_else(|| format!("{}.filter is not a function", what))
}

impl Core {
    pub fn clear_markets(&mut self) { self.ex.clear(); self.fut = Value::Null; self.spot = Value::Null; self.code = [None, None, None]; }

    pub fn set_markets(&mut self, ex: &str, fut: &str, spot: &str) -> R<()> {
        let (ex, fut, spot) = (parse_text(ex)?, parse_text(fut)?, parse_text(spot)?);
        let ex = match ex { Value::Array(a) => a, _ => return Err("ex.find is not a function".into()) };
        let truthy = |v: &Option<Value>| js::truthy(v.as_ref());
        let b1 = find_code(&ex, |n| n.eq_ignore_ascii_case("binance"))?;
        let binance = if truthy(&b1) { b1 } else { find_code(&ex, |n| n.to_ascii_lowercase().contains("binance"))? };
        let coinbase = find_code(&ex, |n| n.to_ascii_lowercase().contains("coinbase"))?;
        let hyper = find_code(&ex, |n| n.to_ascii_lowercase().contains("hyperliquid"))?;
        self.ex = ex;
        self.fut = fut;
        self.spot = spot;
        self.code = [binance, coinbase, hyper];
        Ok(())
    }

    /// symbol of the best market of `coin` on exchange `ex` (0 binance, 1 coinbase, 2 hyperliquid) with buy / sell data, or None
    pub fn want(&self, spot: bool, ex: usize, coin: &str) -> R<Option<Value>> {
        let list = arr_of(if spot { &self.spot } else { &self.fut }, "list")?;
        let code = self.code[ex].as_ref();
        let mut best: Option<(i32, &Value)> = None;
        for x in list {
            if !js::strict_eq(at(x, "exchange")?, code) { continue; }
            let base = at(x, "base_asset")?;
            if !(js::is_str(base, coin) || js::is_str(base, &format!("U{}", coin))) { continue; }
            if !quote_ok(x)? { continue; }
            if matches!(at(x, "is_perpetual")?, Some(Value::Bool(false))) { continue; }
            if matches!(at(x, "has_buy_sell_data")?, Some(Value::Bool(false))) { continue; }
            let i = str_idx(&QUOTE, at(x, "quote_asset")?);
            if best.map(|b| i < b.0).unwrap_or(true) { best = Some((i, x)); }
        }
        Ok(best.and_then(|b| js::get(b.1, "symbol").cloned()))
    }

    /// the perpetual of `coin` on each of the venues that has one: [{symbol, name}]
    pub fn perps(&self, coin: &str) -> R<Value> {
        let fut = arr_of(&self.fut, "m.fut")?;
        let mut out = vec![];
        for name in VENUES {
            let mut c: Option<Value> = None;
            for e in &self.ex {
                if js::is_str(at(e, "name")?, name) { c = js::get(e, "code").cloned(); break; }
            }
            let mut best: Option<(i32, &Value)> = None;
            for x in fut {
                if !js::strict_eq(at(x, "exchange")?, c.as_ref()) || !js::is_str(at(x, "base_asset")?, coin) || !js::truthy(at(x, "is_perpetual")?) || !quote_ok(x)? { continue; }
                let i = str_idx(&PERP_QUOTE, at(x, "quote_asset")?);
                if best.map(|b| i < b.0).unwrap_or(true) { best = Some((i, x)); }
            }
            if let Some((_, x)) = best {
                let mut m = Map::new();
                if let Some(s) = js::get(x, "symbol") { m.insert("symbol".into(), s.clone()); }
                m.insert("name".into(), name.into());
                out.push(Value::Object(m));
            }
        }
        Ok(Value::Array(out))
    }

    pub fn set_hl_meta(&mut self, text: &str) -> R<()> {
        self.hl = Some(parse_text(text)?);
        Ok(())
    }

    pub fn has_hl_meta(&self) -> bool { self.hl.is_some() }

    /// {name, pair} of the Hyperliquid spot market of `coin`, or Null
    pub fn hl_pair(&self, coin: &str) -> R<Value> {
        let m = self.hl.as_ref().ok_or("no meta")?;
        let list = |k: &str| -> R<Vec<Value>> {
            match at(m, k)? {
                Some(v) if js::truthy(Some(v)) => match v { Value::Array(a) => Ok(a.clone()), _ => Err(format!("(m.{} || []).map is not a function", k)) },
                _ => Ok(vec![]),
            }
        };
        let mut tok: HashMap<String, Value> = HashMap::new();
        for t in list("tokens")? {
            if let Some(k) = key_of(at(&t, "index")?) { tok.insert(k, js::get(&t, "name").cloned().unwrap_or(Value::Null)); }
        }
        let quotes = ["USDC", "USDH", "USDT0"];
        let names: Vec<String> = if coin == "HYPE" { vec!["HYPE".into()] } else { vec![format!("U{}", coin)] };
        let tname = |u: &Value, i: usize| -> R<Option<String>> {
            let tk = at(u, "tokens")?;
            let e = match tk { Some(Value::Array(a)) => a.get(i), Some(Value::String(_)) | Some(Value::Object(_)) => None, _ => None };
            Ok(key_of(e).and_then(|k| tok.get(&k)).and_then(|v| v.as_str().map(String::from)))
        };
        let mut best: Option<(usize, Value)> = None;
        for u in list("universe")? {
            let (a, b) = (tname(&u, 0)?, tname(&u, 1)?);
            let (Some(a), Some(b)) = (a, b) else { continue };
            if !names.contains(&a) { continue; }
            let Some(qi) = quotes.iter().position(|q| *q == b) else { continue };
            if best.as_ref().map(|x| qi < x.0).unwrap_or(true) { best = Some((qi, u.clone())); }
        }
        match best {
            None => Ok(Value::Null),
            Some((_, u)) => {
                let (a, b) = (tname(&u, 0)?.unwrap_or_default(), tname(&u, 1)?.unwrap_or_default());
                Ok(json!({"name": js::get(&u, "name").cloned().unwrap_or(Value::Null), "pair": format!("{}/{}", a, b)}))
            }
        }
    }
}

/// One HTTP request: (status, body text, retry-after header). Network failure = Err.
pub async fn fetch(method: &str, url: &str, headers: &[(String, String)], body: Option<String>, timeout_ms: u64) -> anyhow::Result<(u16, String, Option<String>)> {
    let mut r = crate::http::Request { method: method.to_string(), url: url.to_string(), body: body.map(|b| b.into_bytes()), ..Default::default() }.timeout(timeout_ms);
    for (k, v) in headers { r = r.header(k.as_str(), v.as_str()); }
    let res = crate::http::send(r).await?;
    let ra = res.header("retry-after").map(String::from);
    Ok((res.status, res.text(), ra))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cvd_sums() {
        let t = r#"[[1,"0","0","0","10","0","0","50","0","0","30"]]"#;
        assert_eq!(js::stringify(&bn_cvd(t).unwrap(), 0), r#"[{"t":1,"v":10}]"#);
    }
}

/// A Coinbase page is checked as soon as it arrives (the original mapped it right there, so a bad page stops the paging).
pub fn check_page(text: &str, chart: bool) -> R<()> {
    array_of(text, if chart { "(intermediate value).map is not a function" } else { "rows.map is not a function" }).map(|_| ())
}
