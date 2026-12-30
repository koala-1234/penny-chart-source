//! Port of market-widgets.cjs: the macro widgets (VIX, gold, yields, FX ...): quotes with TradingView-style previous closes (Yahoo daily /
//! hourly bars, CNBC 5-minute bars, Japanese MOF csv, Korean kofiabond xml), the chart history (daily files macro-chart-<id>.json, minute
//! bars from Yahoo) and the feed-delay probe. Memory + `market-widget-cache.json` in `root`, written like the original (tmp + rename).
//!
//! What the proxy hands over: the catalog (names are localized, so it is rebuilt from the original module on every language change),
//! the localized texts, and for the Treasury series the result of the JS `macro(id)` callback (Rust cannot call a JS function): an
//! operation that needs one stops with the error message `@@NEED:<id>` before it has any side effect, the proxy calls `macro(id)` and
//! repeats the operation with the answer.
//! Not ported (delegated to the original by the proxy): a custom `fetchQuote`, and catalog entries with `spread` (there are none).
//! Needs the yahoo_auth feature (feed delay uses its cookie + crumb).
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

#[cfg(not(feature = "yahoo_auth"))]
compile_error!("feature market_widgets needs feature yahoo_auth (Yahoo cookie + crumb for the feed delay)");

#[path = "mkt_util.rs"]
mod util;
#[path = "prefs_jsjson.rs"]
mod jsjson;
pub use util::JsErr;
use util::{enc, f, iso, now_ms, ny_offset_ms, parse_date, ymd_dow, Flight, Strings};

type R<T> = Result<T, JsErr>;
const DAY: f64 = 864e5;
/// JS `undefined` inside a value that is still in memory (JSON.stringify drops such keys; `'previousClose' in row` still sees them)
const UNDEF: &str = "\u{1}undefined";
const NEED: &str = "@@NEED:";

static STR: Strings = Strings::new();
fn l(k: &str) -> String {
    STR.l(k)
}
pub fn set_strings(json: &str) {
    STR.set(json);
}

struct Catalog {
    items: Map<String, Value>,
    lang: String,
}
fn catalog_cell() -> &'static RwLock<Option<Arc<Catalog>>> {
    static C: OnceLock<RwLock<Option<Arc<Catalog>>>> = OnceLock::new();
    C.get_or_init(|| RwLock::new(None))
}
pub fn set_catalog(json: &str, lang: &str) {
    if let Ok(Value::Object(items)) = serde_json::from_str::<Value>(json) {
        *catalog_cell().write().unwrap() = Some(Arc::new(Catalog { items, lang: lang.to_string() }));
    }
}
fn catalog() -> Arc<Catalog> {
    catalog_cell().read().unwrap().clone().unwrap_or_else(|| Arc::new(Catalog { items: Map::new(), lang: "ko".into() }))
}
fn info_of(id: &str) -> Option<Map<String, Value>> {
    catalog().items.get(id).and_then(|v| v.as_object()).cloned()
}

// ---- small JS helpers
fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    jsjson::get(v, k)
}
fn opt<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(|v| get(v, k))
}
fn idx0(v: Option<&Value>) -> Option<&Value> {
    v.and_then(|v| v.as_array()).and_then(|a| a.first())
}
fn idx_at(v: Option<&Value>, i: usize) -> Option<&Value> {
    v.and_then(|v| v.as_array()).and_then(|a| a.get(i))
}
fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(|v| v.as_array()).map(|a| a.as_slice()).unwrap_or(&[])
}
fn fin(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        _ => None,
    }
}
fn truthy(v: Option<&Value>) -> bool {
    jsjson::truthy(v)
}
fn num(x: f64) -> Value {
    jsjson::num(x)
}
fn undef() -> Value {
    Value::String(UNDEF.into())
}
fn onum(x: Option<f64>) -> Value {
    x.map(num).unwrap_or_else(undef)
}
fn strip(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(_, x)| x.as_str() != Some(UNDEF)).map(|(k, x)| (k.clone(), strip(x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(strip).collect()),
        x => x.clone(),
    }
}
pub fn text(v: &Value) -> String {
    util::stringify(&strip(v))
}
fn err_prop(null: bool, key: &str) -> JsErr {
    JsErr::new(format!("Cannot read properties of {} (reading '{}')", if null { "null" } else { "undefined" }, key))
}
/// result.meta.<key> where `meta` must exist (TypeError otherwise)
fn meta_prop<'a>(result: &'a Value, key: &str) -> R<Option<&'a Value>> {
    match get(result, "meta") {
        Some(m @ Value::Object(_)) => Ok(get(m, key)),
        Some(Value::Null) => Err(err_prop(true, key)),
        Some(_) => Ok(None),
        None => Err(err_prop(false, key)),
    }
}
fn day_str(ms: f64) -> R<String> {
    util::day_of(ms).map_err(JsErr::new)
}
fn iso_str(ms: f64) -> R<String> {
    iso(ms).map_err(JsErr::new)
}
fn is_ws(c: char) -> bool {
    jsjson::is_js_ws(c)
}
fn is_need(e: &JsErr) -> bool {
    e.message.starts_with(NEED)
}
fn need(id: &str) -> JsErr {
    JsErr::new(format!("{NEED}{id}"))
}

// ---- HTTP (the module's `request`)
async fn request_raw(url: &str) -> R<crate::http::Response> {
    let req = crate::http::Request::get(url).header("User-Agent", "Penny Chart market display").timeout(12000);
    let res = crate::http::send(req).await?;
    if !res.ok() {
        return Err(JsErr::new(format!("{}{}", l("ui.8858cde4c0dd"), res.status)));
    }
    Ok(res)
}
async fn request_json(url: &str) -> R<Value> {
    Ok(request_raw(url).await?.json()?)
}
async fn request_text(url: &str) -> R<String> {
    Ok(request_raw(url).await?.text())
}
/// raw.chart (raw may not be null)
fn chart_of(raw: &Value) -> R<Option<&Value>> {
    if raw.is_null() {
        return Err(err_prop(true, "chart"));
    }
    Ok(get(raw, "chart"))
}
fn chart_result0(raw: &Value) -> R<Option<&Value>> {
    Ok(idx0(opt(chart_of(raw)?, "result")))
}
fn chart_error(raw: &Value) -> Option<String> {
    let d = opt(opt(get(raw, "chart"), "error"), "description");
    if truthy(d) { Some(jsjson::to_js_string(d.unwrap())) } else { None }
}

// ---- previous closes
/// close of the last session before the quote's own day (exchange dates, gmtoffset)
fn yahoo_previous(result: &Value) -> R<Option<f64>> {
    let q = idx0(opt(get(result, "indicators"), "quote"));
    let t = arr(get(result, "timestamp"));
    let off = {
        let o = f(opt(get(result, "meta"), "gmtoffset"));
        if o.is_nan() { 0.0 } else { o }
    };
    let day = |x: &Value| day_str((f(Some(x)) + off) * 1000.0);
    let now = match meta_prop(result, "regularMarketTime")? {
        Some(v) => day(v)?,
        None => return Err(JsErr::new("Invalid time value")),
    };
    for i in (0..t.len()).rev() {
        let d = day(&t[i])?;
        if d >= now {
            continue;
        }
        return Ok(match fin(idx_at(opt(q, "close"), i)) {
            Some(c) if c > 0.0 && parse_date(&now) - parse_date(&d) <= 8.0 * DAY => Some(c),
            _ => None,
        });
    }
    Ok(None)
}

type Hourly = (f64, Vec<f64>, Vec<Value>);
fn hourly_cache() -> &'static Mutex<HashMap<String, Hourly>> {
    static C: OnceLock<Mutex<HashMap<String, Hourly>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}
async fn hourly(symbol: &str) -> Hourly {
    let hit = hourly_cache().lock().unwrap().get(symbol).cloned();
    if let Some(h) = hit {
        if !(now_ms() - h.0 > 10.0 * 60e3) {
            return h;
        }
    }
    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=60m&range=5d", enc(symbol));
    let h: Hourly = match request_json(&url).await {
        Ok(raw) => match chart_result0(&raw) {
            Ok(r) => (
                now_ms(),
                arr(opt(r, "timestamp")).iter().map(|x| f(Some(x))).collect(),
                arr(opt(idx0(opt(opt(r, "indicators"), "quote")), "close")).to_vec(),
            ),
            Err(_) => (now_ms(), vec![], vec![]),
        },
        Err(_) => (now_ms(), vec![], vec![]),
    };
    hourly_cache().lock().unwrap().insert(symbol.to_string(), h.clone());
    h
}

/// the latest 17:00 New York before ms
fn ny_cutoff(ms: f64) -> f64 {
    let off = ny_offset_ms(ms);
    let (y, m, d, _) = ymd_dow(ms + off);
    let mut cut = util::days_from_civil(y, m, d) as f64 * DAY + 17.0 * 3600e3 - off;
    if cut > ms {
        cut -= DAY;
    }
    cut
}
fn utc_cutoff(ms: f64) -> f64 {
    (ms / DAY).floor() * DAY
}
fn dxy_cutoff(ms: f64) -> f64 {
    let cut = ny_cutoff(ms) + 7200e3;
    if cut > ms { cut - DAY } else { cut }
}
fn fx_cutoff(ms: f64) -> f64 {
    let cut = ny_cutoff(ms) + 3600e3;
    if cut > ms { cut - DAY } else { cut }
}
async fn ny_close(symbol: &str, result: &Value, cutoff: fn(f64) -> f64) -> Option<f64> {
    let at = f(opt(get(result, "meta"), "regularMarketTime")) * 1000.0;
    if !at.is_finite() {
        return None;
    }
    let cut = cutoff(at);
    let h = hourly(symbol).await;
    for i in (0..h.1.len()).rev() {
        let end = (h.1[i] + 3600.0) * 1000.0;
        if end > cut {
            continue;
        }
        if cut - end > 4.0 * DAY {
            break;
        }
        if let Some(c) = fin(h.2.get(i)) {
            if c > 0.0 {
                return Some(c);
            }
        }
    }
    None
}

// ---- CNBC
fn bars_cache() -> &'static Mutex<HashMap<String, (f64, Vec<Value>)>> {
    static C: OnceLock<Mutex<HashMap<String, (f64, Vec<Value>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}
fn quote_bars_cache() -> &'static Mutex<HashMap<String, (f64, Vec<(f64, f64)>)>> {
    static C: OnceLock<Mutex<HashMap<String, (f64, Vec<(f64, f64)>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}
fn settle_cache() -> &'static Mutex<HashMap<String, (f64, Option<f64>)>> {
    static C: OnceLock<Mutex<HashMap<String, (f64, Option<f64>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}
async fn cnbc_5d(code: &str) -> R<Value> {
    request_json(&format!("https://ts-api.cnbc.com/harmony/app/charts/5D.json?symbol={}", enc(code))).await
}
fn price_bars(j: &Value) -> Vec<Value> {
    arr(opt(get(j, "barData"), "priceBars")).to_vec()
}
/// last London-session value per UTC date for the last five days: date -> (ms, close)
async fn cnbc_days(code: &str) -> R<std::collections::BTreeMap<String, (f64, f64)>> {
    let hit = bars_cache().lock().unwrap().get(code).cloned();
    let bars = match hit {
        Some(h) if !(now_ms() - h.0 > 5.0 * 60e3) => h.1,
        _ => {
            let j = cnbc_5d(code).await?;
            let b = price_bars(&j);
            bars_cache().lock().unwrap().insert(code.to_string(), (now_ms(), b.clone()));
            b
        }
    };
    let mut days = std::collections::BTreeMap::new();
    for x in &bars {
        let ms = f(get(x, "tradeTimeinMills"));
        let c = f(get(x, "close"));
        if !ms.is_finite() || !(c > 0.0) {
            continue;
        }
        if ms.abs() > 8.64e15 {
            return Err(JsErr::new("Invalid time value"));
        }
        let m = ((ms / 60000.0).floor() as i64).rem_euclid(1440);
        if m < 420 || m > 1110 {
            continue;
        }
        days.insert(day_str(ms)?, (ms, c));
    }
    Ok(days)
}
async fn cnbc_session(code: &str) -> R<Map<String, Value>> {
    let days = cnbc_days(code).await?;
    let list: Vec<_> = days.iter().collect();
    let cur = list.last().ok_or_else(|| JsErr::new(l("ui.721bc35ab895")))?;
    let prev = if list.len() >= 2 { list.get(list.len() - 2) } else { None };
    let mut m = Map::new();
    m.insert("price".into(), num(cur.1 .1));
    m.insert(
        "previousClose".into(),
        match prev {
            Some(p) if parse_date(cur.0) - parse_date(p.0) <= 8.0 * DAY => num(p.1 .1),
            _ => Value::Null,
        },
    );
    m.insert("timestamp".into(), json!(iso_str(cur.1 .0)?));
    m.insert("source".into(), json!("CNBC"));
    Ok(m)
}
async fn cnbc_quote(code: &str, mode: &str) -> R<Map<String, Value>> {
    let hit = quote_bars_cache().lock().unwrap().get(code).cloned();
    let bars = match hit {
        Some(h) if !(now_ms() - h.0 > 60e3) => h.1,
        _ => {
            let j = cnbc_5d(code).await?;
            let b: Vec<(f64, f64)> = price_bars(&j)
                .iter()
                .map(|x| (f(get(x, "tradeTimeinMills")), f(get(x, "close"))))
                .filter(|(ms, c)| ms.is_finite() && *c > 0.0)
                .collect();
            quote_bars_cache().lock().unwrap().insert(code.to_string(), (now_ms(), b.clone()));
            b
        }
    };
    let mut last = *bars.last().ok_or_else(|| JsErr::new(l("ui.721bc35ab895")))?;
    let mut prev: Option<(f64, f64)> = None;
    if mode == "ny" {
        let cut = ny_cutoff(last.0) + 5.0 * 60e3;
        prev = bars.iter().rev().find(|b| b.0 <= cut).copied();
    } else if mode == "tokyo" {
        let cut_of = |d: &str| parse_date(d) + 6.5 * 3600e3;
        let bar_by = |cut: f64| bars.iter().rev().find(|b| b.0 <= cut).copied();
        let today = day_str(last.0)?;
        let shown = if last.0 > cut_of(&today) { bar_by(cut_of(&today)) } else { Some(last) };
        if let Some(s) = shown {
            last = s;
        }
        let last_day = day_str(last.0)?;
        let mut days: Vec<String> = Vec::new();
        for b in &bars {
            let d = day_str(b.0)?;
            if !days.contains(&d) {
                days.push(d);
            }
        }
        days.retain(|d| *d < last_day);
        days.sort();
        if let Some(d) = days.last() {
            prev = bar_by(cut_of(d));
        }
    } else {
        let day = day_str(last.0)?;
        for b in bars.iter().rev() {
            if day_str(b.0)? < day {
                prev = Some(*b);
                break;
            }
        }
    }
    let mut m = Map::new();
    m.insert("price".into(), num(last.1));
    m.insert("previousClose".into(), match prev { Some(p) if last.0 - p.0 <= 8.0 * DAY => num(p.1), _ => Value::Null });
    m.insert("timestamp".into(), json!(iso_str(last.0)?));
    m.insert("source".into(), json!("CNBC"));
    Ok(m)
}
async fn settlement(symbol: &str) -> Option<f64> {
    let hit = settle_cache().lock().unwrap().get(symbol).cloned();
    if let Some(h) = hit {
        if !(now_ms() - h.0 > 10.0 * 60e3) {
            return h.1;
        }
    }
    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=1d", enc(symbol));
    let mut v = None;
    if let Ok(raw) = request_json(&url).await {
        if let Ok(r) = chart_result0(&raw) {
            let x = f(opt(opt(r, "meta"), "chartPreviousClose"));
            if x > 0.0 {
                v = Some(x);
            }
        }
    }
    settle_cache().lock().unwrap().insert(symbol.to_string(), (now_ms(), v));
    v
}
async fn checked_previous(symbol: &str, result: &Value) -> R<Option<f64>> {
    if symbol.ends_with("=F") { Ok(settlement(symbol).await) } else { yahoo_previous(result) }
}

// ---- Japan / Korea
fn split_lines(text: &str) -> Vec<String> {
    let t = text.trim_matches(is_ws);
    t.split('\n').map(|s| s.strip_suffix('\r').unwrap_or(s).to_string()).collect()
}
fn cells(line: &str) -> Vec<String> {
    line.split(',').map(|v| v.replace('"', "").trim_matches(is_ws).to_string()).collect()
}
/// /Date/i.test(l) && /5|10/.test(l)
fn has_digit5_10(l: &str) -> bool {
    l.to_lowercase().contains("date") && (l.contains('5') || l.contains("10"))
}
/// /^<year>(?:\s|Y|$)/i
fn year_col(s: &str, year: &str) -> bool {
    match s.strip_prefix(year) {
        Some(rest) => rest.is_empty() || rest.starts_with(is_ws) || rest.starts_with('Y') || rest.starts_with('y'),
        None => false,
    }
}
/// /^\d{4}\/\d{1,2}\/\d{1,2}$/ (full) or /^\d{4}\// (prefix only)
fn date_slash(s: &str, full: bool) -> bool {
    let b = s.as_bytes();
    if b.len() < 5 || !b[..4].iter().all(u8::is_ascii_digit) || b[4] != b'/' {
        return false;
    }
    if !full {
        return true;
    }
    let parts: Vec<&str> = s[5..].split('/').collect();
    parts.len() == 2 && parts.iter().all(|p| (1..=2).contains(&p.len()) && p.bytes().all(|c| c.is_ascii_digit()))
}
fn num_str(v: Option<&String>) -> Option<f64> {
    let s = v?;
    let n = f(Some(&Value::String(s.clone())));
    n.is_finite().then_some(n)
}
pub fn parse_japan(text: &str, year: &str) -> R<Map<String, Value>> {
    let lines = split_lines(text);
    let header = lines.iter().position(|l| has_digit5_10(l)).ok_or_else(|| JsErr::new(l("ui.8d0d9d15ed3a")))?;
    let head = cells(&lines[header]);
    let idx = head.iter().position(|s| year_col(s, year)).ok_or_else(|| JsErr::new(l("ui.0a4b21d47e90")))?;
    let usable = |v: &Vec<String>, full: bool| {
        v.first().map_or(false, |d| date_slash(d, full)) && v.get(idx).map_or(false, |x| x.as_str() != "" && x.as_str() != "-") && num_str(v.get(idx)).is_some()
    };
    for i in (header + 1..lines.len()).rev() {
        let values = cells(&lines[i]);
        if usable(&values, true) {
            let mut prev = None;
            let mut j = i;
            while j > header + 1 && prev.is_none() {
                j -= 1;
                let v = cells(&lines[j]);
                if usable(&v, false) {
                    prev = num_str(v.get(idx));
                }
            }
            let mut m = Map::new();
            m.insert("price".into(), num(num_str(values.get(idx)).unwrap()));
            m.insert("previousClose".into(), onum(prev));
            m.insert("timestamp".into(), json!(values[0]));
            m.insert("source".into(), json!(l("ui.e40cf9c9af1c")));
            return Ok(m);
        }
    }
    Err(JsErr::new(l("ui.db5fcfb807d7")))
}
/// block.match(/<valN>([^<]*)<\/valN>/)?.[1]?.trim()
fn val_field(block: &str, n: u32) -> Option<String> {
    let open = format!("<val{n}>");
    let close = format!("</val{n}>");
    let mut from = 0;
    while let Some(p) = block[from..].find(&open) {
        let start = from + p + open.len();
        let rest = &block[start..];
        let end = rest.find('<').unwrap_or(rest.len());
        if rest[end..].starts_with(&close) {
            return Some(rest[..end].trim_matches(is_ws).to_string());
        }
        from += p + 1;
    }
    None
}
pub fn parse_korea(xml: &str, year: &str, date: &str) -> R<Map<String, Value>> {
    let (o, c) = ("<BISComDspDatDTO>", "</BISComDspDatDTO>");
    let mut from = 0;
    while let Some(p) = xml[from..].find(o) {
        let s = from + p + o.len();
        let Some(e) = xml[s..].find(c) else { break };
        let block = &xml[s..s + e];
        from = s + e + c.len();
        if val_field(block, 1).as_deref() != Some(&format!("국고채권({year}년)")) {
            continue;
        }
        let raw = val_field(block, 4).filter(|x| !x.is_empty()).or_else(|| val_field(block, 3));
        if let Some(raw) = raw.filter(|x| !x.is_empty()) {
            let n = f(Some(&Value::String(raw)));
            if n.is_finite() {
                let mut m = Map::new();
                m.insert("price".into(), num(n));
                m.insert("timestamp".into(), json!(date));
                m.insert("source".into(), json!(l("ui.d3ac8b195995")));
                return Ok(m);
            }
        }
    }
    Err(JsErr::new(l("ui.b3cee23f788a")))
}
#[derive(Clone)]
struct KrRates {
    date: String,
    xml: String,
}
async fn korea_call(func: &str, date: &str) -> R<String> {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><message><proframeHeader><pfmAppName>BIS-KOFIABOND</pfmAppName><pfmSvcName>BISLastAskPrcROPSrchSO</pfmSvcName><pfmFnName>{func}</pfmFnName></proframeHeader><systemHeader></systemHeader><BISComDspDatDTO>{}</BISComDspDatDTO></message>",
        if date.is_empty() { String::new() } else { format!("<val1>{date}</val1>") }
    );
    let req = crate::http::Request::post("https://www.kofiabond.or.kr/proframeWeb/XMLSERVICES/", body.into_bytes())
        .header("Content-Type", "application/x-www-form-urlencoded;charset=UTF-8")
        .header("Referer", "https://www.kofiabond.or.kr/")
        .timeout(12000);
    let res = crate::http::send(req).await?;
    if !res.ok() {
        return Err(JsErr::new(format!("{}{}", l("ui.33b48f6af9ee"), res.status)));
    }
    Ok(res.text())
}
async fn korea_rates(requested: &str) -> R<KrRates> {
    let max = if requested.is_empty() { korea_call("getExistMaxDate", "").await? } else { String::new() };
    let date = if !requested.is_empty() {
        requested.to_string()
    } else {
        // max.match(/<val1>(\d{8})<\/val1>/)?.[1]
        let mut found = None;
        let mut from = 0;
        while let Some(p) = max[from..].find("<val1>") {
            let s = from + p + 6;
            if max.len() >= s + 8 && max.as_bytes()[s..s + 8].iter().all(u8::is_ascii_digit) && max[s + 8..].starts_with("</val1>") {
                found = Some(max[s..s + 8].to_string());
                break;
            }
            from += p + 1;
        }
        found.ok_or_else(|| JsErr::new(l("ui.afb4329ecd29")))?
    };
    let shown = format!("{}-{}-{}", date.get(..4).unwrap_or(""), date.get(4..6).unwrap_or(""), date.get(6..).unwrap_or(""));
    Ok(KrRates { date: shown, xml: korea_call("listDay", &date).await? })
}
#[derive(Clone)]
struct KrJob {
    latest: KrRates,
    prev: Option<KrRates>,
}

/// one shared job that stays (settled or failed) for an hour, like `japanJob` / `koreaJob` with their 1 h timers
struct Timed<T>(Mutex<Option<(Arc<tokio::sync::OnceCell<T>>, Arc<Mutex<Option<Instant>>>)>>);
impl<T: Clone> Timed<T> {
    fn new() -> Self {
        Timed(Mutex::new(None))
    }
    async fn get<F: Future<Output = T>>(&self, job: F) -> T {
        let (cell, settled) = {
            let mut g = self.0.lock().unwrap();
            let reuse = match &*g {
                Some((_, s)) => s.lock().unwrap().map_or(true, |t| t.elapsed() < Duration::from_secs(3600)),
                None => false,
            };
            if !reuse {
                *g = Some((Arc::new(tokio::sync::OnceCell::new()), Arc::new(Mutex::new(None))));
            }
            let (c, s) = g.as_ref().unwrap();
            (c.clone(), s.clone())
        };
        let v = cell.get_or_init(|| job).await.clone();
        let mut s = settled.lock().unwrap();
        if s.is_none() {
            *s = Some(Instant::now());
        }
        v
    }
}

// ---- Treasury series handed over by the proxy
#[derive(Default)]
pub struct Macros {
    pub has: bool,
    map: HashMap<String, Result<Value, String>>,
}
impl Macros {
    pub fn parse(has: bool, json: &str) -> Macros {
        let mut m = Macros { has, map: HashMap::new() };
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(json) {
            for (k, v) in o {
                if let Some(e) = v.get("err").and_then(|e| e.as_str()) {
                    m.map.insert(k, Err(e.to_string()));
                } else {
                    m.map.insert(k, Ok(v.get("ok").cloned().unwrap_or(Value::Null)));
                }
            }
        }
        m
    }
    fn get(&self, id: &str) -> R<Value> {
        match self.map.get(id) {
            Some(Ok(v)) => Ok(v.clone()),
            Some(Err(e)) => Err(JsErr::new(e.clone())),
            None => Err(need(id)),
        }
    }
}

fn yahoo_of(symbol: &str, info: Option<&Map<String, Value>>) -> Option<String> {
    if let Some(s) = info.and_then(|i| i.get("symbol")).and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    match symbol {
        "US5Y" => Some("^FVX".into()),
        "US10Y" => Some("^TNX".into()),
        "US30Y" => Some("^TYX".into()),
        _ => None,
    }
}
fn info_str<'a>(info: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    info.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty())
}
fn yahoo_source(info: &Map<String, Value>) -> String {
    let fut = info_str(info, "symbol").map_or(false, |s| s.ends_with("=F"));
    format!("{}{}", l("ui.bb4c4faa4957"), if fut { l("ui.cf9244a8ef9b") } else { String::new() })
}

fn bar(time: Value, o: f64, h: f64, lo: f64, c: f64, v: f64) -> Value {
    json!({"time": time, "open": num(o), "high": num(h), "low": num(lo), "close": num(c), "volume": num(v)})
}
fn bt(b: &Value) -> f64 {
    f(get(b, "time"))
}
fn merge_into(old: &mut Value, b: &Value) {
    let m = old.as_object_mut().unwrap();
    let hi = f(m.get("high")).max(f(get(b, "high")));
    let lo = f(m.get("low")).min(f(get(b, "low")));
    let vol = f(m.get("volume")) + f(get(b, "volume"));
    m.insert("high".into(), num(hi));
    m.insert("low".into(), num(lo));
    m.insert("close".into(), get(b, "close").cloned().unwrap_or(Value::Null));
    m.insert("volume".into(), num(vol));
}
fn num_key(x: f64) -> u64 {
    if x.is_nan() { f64::NAN.to_bits() } else if x == 0.0 { 0 } else { x.to_bits() }
}
fn sort_bars(bars: &mut [Value]) {
    bars.sort_by(|a, b| bt(a).partial_cmp(&bt(b)).unwrap_or(std::cmp::Ordering::Equal));
}
/// Yahoo-style bar: time / open / high / low / close all finite numbers
fn yahoo_bar(t: Option<&Value>, v: &Value, i: usize) -> Option<(f64, f64, f64, f64, f64, f64)> {
    let g = |k: &str| idx_at(get(v, k), i);
    let (time, o, h, lo, c) = (fin(t)?, fin(g("open"))?, fin(g("high"))?, fin(g("low"))?, fin(g("close"))?);
    let vol = {
        let x = g("volume");
        if truthy(x) { f(x) } else { 0.0 }
    };
    Some((time, o, h, lo, c, vol))
}
/// v.open / high / low / close / volume must exist for the loop to start (TypeError otherwise)
fn check_series(v: &Value, n: usize) -> R<()> {
    if n > 0 {
        for k in ["open", "high", "low", "close", "volume"] {
            if !matches!(get(v, k), Some(Value::Array(_)) | Some(Value::Object(_)) | Some(Value::String(_))) {
                return Err(JsErr::new("Cannot read properties of undefined (reading '0')"));
            }
        }
    }
    Ok(())
}

const INTRADAY: [(&str, &str, &str, f64); 8] = [
    ("1m", "1m", "7d", 60.0),
    ("3m", "1m", "7d", 180.0),
    ("5m", "5m", "60d", 300.0),
    ("15m", "15m", "60d", 900.0),
    ("30m", "30m", "60d", 1800.0),
    ("1h", "60m", "730d", 3600.0),
    ("2h", "60m", "730d", 7200.0),
    ("4h", "60m", "730d", 14400.0),
];
fn base_sec(base: &str) -> f64 {
    match base {
        "1m" => 60.0,
        "5m" => 300.0,
        "15m" => 900.0,
        "30m" => 1800.0,
        _ => 3600.0,
    }
}
fn norm_interval(v: Option<&Value>) -> String {
    let t = if truthy(v) { jsjson::to_js_string(v.unwrap()) } else { "1d".to_string() };
    let low = t.to_lowercase();
    if t == "1M" || low == "1mo" {
        "1mo".into()
    } else if low == "1w" {
        "1w".into()
    } else if low == "1d" || low == "d" {
        "1d".into()
    } else if low.len() > 1 && low.ends_with('h') && low[..low.len() - 1].bytes().all(|c| c.is_ascii_digit()) {
        low
    } else {
        t
    }
}

// ---- the service
fn file_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}
pub struct MarketWidgets {
    root: PathBuf,
    cache: Mutex<Map<String, Value>>,
    flight: Flight<R<Value>>,
    japan: Timed<R<String>>,
    korea: Timed<R<KrJob>>,
    intraday: Mutex<HashMap<String, (f64, Value)>>,
    delay: Mutex<HashMap<String, (f64, Value)>>,
}

impl MarketWidgets {
    pub fn new(root: PathBuf) -> Self {
        let cache = match jsjson::read_json(&root.join("market-widget-cache.json")) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        MarketWidgets { root, cache: Mutex::new(cache), flight: Flight::new(), japan: Timed::new(), korea: Timed::new(), intraday: Mutex::new(HashMap::new()), delay: Mutex::new(HashMap::new()) }
    }

    /// the `ids` argument check of quotes(): array, at most 40, all known
    pub fn validate(ids: &Value) -> R<()> {
        let bad = match ids.as_array() {
            Some(a) => a.len() > 40 || a.iter().any(|id| id.as_str().map_or(true, |s| info_of(s).is_none())),
            None => true,
        };
        if bad { Err(JsErr::new(l("ui.3cd45a83e0e2"))) } else { Ok(()) }
    }

    fn row_of(id: &str, info: &Map<String, Value>, value: &Map<String, Value>) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        for (k, v) in info.iter().chain(value.iter()) {
            m.insert(k.clone(), v.clone());
        }
        m.insert("fetchedAt".into(), num(now_ms()));
        Value::Object(m)
    }

    pub async fn quote(&self, id: &str, macros: &Macros) -> R<Value> {
        let info = info_of(id).ok_or_else(|| JsErr::new(l("ui.fbb9a6f83e6c")))?;
        let old = self.cache.lock().unwrap().get(id).filter(|o| o.is_object()).cloned();
        if let Some(o) = &old {
            let ttl = if info_str(&info, "symbol").is_some() { 60000.0 } else { 3600000.0 };
            if get(o, "previousClose").is_some() && now_ms() - f(get(o, "fetchedAt")) < ttl {
                return Ok(o.clone());
            }
        }
        self.flight.run(id, self.job(id, &info, old, macros)).await
    }

    async fn job(&self, id: &str, info: &Map<String, Value>, old: Option<Value>, macros: &Macros) -> R<Value> {
        let failed = |msg: String| -> Value {
            match &old {
                Some(o) => {
                    let mut m = o.as_object().cloned().unwrap_or_default();
                    m.insert("stale".into(), Value::Bool(true));
                    m.insert("error".into(), json!(msg));
                    Value::Object(m)
                }
                None => {
                    let mut m = Map::new();
                    m.insert("id".into(), json!(id));
                    for (k, v) in info {
                        m.insert(k.clone(), v.clone());
                    }
                    m.insert("price".into(), Value::Null);
                    m.insert("error".into(), json!(msg));
                    Value::Object(m)
                }
            }
        };
        match self.compute(id, info, macros).await {
            Err(e) if is_need(&e) => Err(e),
            Err(e) => Ok(failed(e.message)),
            Ok(value) => {
                let row = Self::row_of(id, info, &value);
                // insert, serialize and write under one lock: the JS does all three without yielding
                let written = {
                    let mut c = self.cache.lock().unwrap();
                    c.insert(id.to_string(), row.clone());
                    let text = util::stringify(&strip(&Value::Object(c.clone())));
                    let file = self.root.join("market-widget-cache.json");
                    let tmp = self.root.join("market-widget-cache.json.tmp");
                    jsjson::write_atomic(&file, &tmp, &text)
                };
                match written {
                    Ok(()) => Ok(row),
                    Err(e) => Ok(failed(e)),
                }
            }
        }
    }

    async fn compute(&self, id: &str, info: &Map<String, Value>, macros: &Macros) -> R<Map<String, Value>> {
        if let Some(code) = info_str(info, "quoteCnbc") {
            return cnbc_quote(code, info_str(info, "cnbcClose").unwrap_or("")).await;
        }
        if let Some(code) = info_str(info, "cnbc") {
            return cnbc_session(code).await;
        }
        if let Some(tid) = info_str(info, "treasury") {
            if !macros.has {
                return Err(JsErr::new(l("ui.721bc35ab895")));
            }
            let d = macros.get(tid)?;
            let pts: Vec<&Value> = arr(get(&d, "points")).iter().filter(|x| fin(get(x, "value")).is_some()).collect();
            let last = pts.last().ok_or_else(|| JsErr::new(l("ui.721bc35ab895")))?;
            let prev = if pts.len() >= 2 { fin(get(pts[pts.len() - 2], "value")) } else { None };
            let mut m = Map::new();
            m.insert("price".into(), num(fin(get(last, "value")).unwrap()));
            m.insert("previousClose".into(), prev.map(num).unwrap_or(Value::Null));
            m.insert("timestamp".into(), json!(iso_str(f(get(last, "time")) * 1000.0)?));
            m.insert("source".into(), get(&d, "source").cloned().unwrap_or_else(undef));
            return Ok(m);
        }
        if truthy(info.get("macro")) {
            let y = match id {
                "US5Y" => "^FVX",
                "US10Y" => "^TNX",
                "US30Y" => "^TYX",
                _ => "undefined",
            };
            let raw = request_json(&format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=5d", enc(y))).await?;
            let r0 = chart_result0(&raw)?;
            let meta = opt(r0, "meta");
            let Some(price) = fin(opt(meta, "regularMarketPrice")) else { return Err(JsErr::new(l("ui.721bc35ab895"))) };
            let mut m = Map::new();
            m.insert("price".into(), num(price));
            m.insert("previousClose".into(), onum(yahoo_previous(r0.unwrap())?));
            m.insert("timestamp".into(), json!(iso_str(f(opt(meta, "regularMarketTime")) * 1000.0)?));
            m.insert("source".into(), json!(l("ui.d16faacebac3")));
            return Ok(m);
        }
        if truthy(info.get("jp")) {
            let year = jsjson::to_js_string(info.get("jp").unwrap());
            let text = self.japan.get(async { request_text("https://www.mof.go.jp/english/policy/jgbs/reference/interest_rate/jgbcme.csv").await }).await?;
            return parse_japan(&text, &year);
        }
        if let Some(kr) = info_str(info, "kr") {
            let rates = self
                .korea
                .get(async {
                    let latest = korea_rates("").await?;
                    let end = parse_date(&format!("{}T00:00:00Z", latest.date));
                    let mut prev = None;
                    let mut i = 1;
                    while i <= 7 && prev.is_none() {
                        let ms = end - i as f64 * DAY;
                        i += 1;
                        let dow = ymd_dow(ms).3;
                        if dow == 0 || dow == 6 {
                            continue;
                        }
                        if let Ok(d) = day_str(ms) {
                            if let Ok(r) = korea_rates(&d.replace('-', "")).await {
                                if r.xml.contains("국고채권") {
                                    prev = Some(r);
                                }
                            }
                        }
                    }
                    Ok(KrJob { latest, prev })
                })
                .await?;
            let year = jsjson::to_js_string(&num(f(Some(&Value::String(kr.to_string())))));
            let mut value = parse_korea(&rates.latest.xml, &year, &rates.latest.date)?;
            if let Some(p) = &rates.prev {
                if let Ok(v) = parse_korea(&p.xml, &year, &p.date) {
                    value.insert("previousClose".into(), v.get("price").cloned().unwrap());
                }
            }
            return Ok(value);
        }
        // Yahoo daily candles
        let symbol = info_str(info, "symbol").unwrap_or("undefined");
        let quote_only = truthy(info.get("quoteOnly"));
        let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range={}", enc(symbol), if quote_only { "1d" } else { "5d" });
        let data = request_json(&url).await?;
        let result = chart_result0(&data)?;
        let price = match result {
            Some(r) => fin(meta_prop(r, "regularMarketPrice")?),
            None => None,
        };
        let (Some(result), Some(price)) = (result, price) else {
            return Err(JsErr::new(chart_error(&data).unwrap_or_else(|| l("ui.7061faacf3ab"))));
        };
        let prev = if quote_only {
            let c = f(meta_prop(result, "chartPreviousClose")?);
            if c > 0.0 { Some(c) } else { None }
        } else if truthy(info.get("close17")) {
            ny_close(symbol, result, ny_cutoff).await
        } else if symbol.ends_with("=X") {
            ny_close(symbol, result, fx_cutoff).await
        } else if symbol == "DX-Y.NYB" {
            ny_close(symbol, result, dxy_cutoff).await
        } else if truthy(info.get("utc0")) {
            ny_close(symbol, result, utc_cutoff).await
        } else {
            checked_previous(symbol, result).await?
        };
        let mut m = Map::new();
        m.insert("price".into(), num(price));
        m.insert("previousClose".into(), onum(prev));
        m.insert("timestamp".into(), json!(iso_str(f(meta_prop(result, "regularMarketTime")?) * 1000.0)?));
        m.insert("source".into(), json!(l("ui.bb4c4faa4957")));
        Ok(m)
    }

    // ---- history
    async fn intraday(&self, symbol: &str, info: &Map<String, Value>, iv: &str) -> R<Value> {
        let (_, base, range, size) = *INTRADAY.iter().find(|x| x.0 == iv).unwrap();
        let key = format!("{symbol}|{iv}");
        if let Some((at, data)) = self.intraday.lock().unwrap().get(&key) {
            if now_ms() - at < 55000.0 {
                return Ok(data.clone());
            }
        }
        let y = yahoo_of(symbol, Some(info)).unwrap_or_else(|| "undefined".into());
        let raw = request_json(&format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval={}&range={}", enc(&y), base, range)).await?;
        let r = chart_result0(&raw)?;
        let v = idx0(opt(opt(r, "indicators"), "quote"));
        let (Some(r), Some(v)) = (r, v) else { return Err(JsErr::new(chart_error(&raw).unwrap_or_else(|| l("ui.d1ed5bf5772a")))) };
        let ts = arr(get(r, "timestamp"));
        check_series(v, ts.len())?;
        let mut order: Vec<u64> = vec![];
        let mut buckets: HashMap<u64, Value> = HashMap::new();
        for i in 0..ts.len() {
            let Some((time, o, h, lo, c, vol)) = yahoo_bar(Some(&ts[i]), v, i) else { continue };
            if h < o.max(c) || lo > o.min(c) {
                continue;
            }
            let t = if size == base_sec(base) { time } else { (time / size).floor() * size };
            let b = bar(num(t), o, h, lo, c, vol);
            let k = num_key(t);
            match buckets.get_mut(&k) {
                Some(old) => merge_into(old, &b),
                None => {
                    order.push(k);
                    buckets.insert(k, b);
                }
            }
        }
        let mut bars: Vec<Value> = order.iter().map(|k| buckets.remove(k).unwrap()).collect();
        sort_bars(&mut bars);
        if bars.len() > 1 {
            let n = bars.len();
            let (pt, lt) = (bt(&bars[n - 2]), bt(&bars[n - 1]));
            let t = pt + ((lt - pt) / size).floor() * size;
            if t == pt {
                let last = bars.pop().unwrap();
                merge_into(bars.last_mut().unwrap(), &last);
            } else {
                bars[n - 1].as_object_mut().unwrap().insert("time".into(), num(t));
            }
        }
        if bars.is_empty() {
            return Err(JsErr::new(l("ui.d1ed5bf5772a")));
        }
        let data = json!({
            "bars": bars,
            "source": yahoo_source(info),
            "unit": info.get("unit").cloned().unwrap_or_else(undef),
            "name": info.get("name").cloned().unwrap_or_else(undef),
            "fetchedAt": num(now_ms()),
        });
        self.intraday.lock().unwrap().insert(key, (now_ms(), data.clone()));
        Ok(data)
    }

    pub async fn history(&self, args: &Value, macros: &Macros) -> R<Value> {
        let symbol_v = get(args, "symbol");
        let info = symbol_v.and_then(|s| s.as_str()).and_then(info_of).ok_or_else(|| JsErr::new(l("ui.68388dfda389")))?;
        let symbol = symbol_v.unwrap().as_str().unwrap();
        let iv = norm_interval(get(args, "interval"));
        let before = fin(get(args, "before"));
        let count = {
            let c = get(args, "countBack").map(|v| f(Some(v))).unwrap_or(300.0);
            let c = if c.is_nan() || c == 0.0 { 300.0 } else { c };
            c.max(20.0).min(5000.0)
        };
        if INTRADAY.iter().any(|x| x.0 == iv) {
            if yahoo_of(symbol, Some(&info)).is_none() {
                let name = info.get("name").map(jsjson::to_js_string).unwrap_or_else(|| "undefined".into());
                return Err(JsErr::new(if catalog().lang == "en" {
                    format!("{name} is published once a day, so only daily, weekly and monthly bars exist.")
                } else {
                    format!("{name}은(는) 하루 한 번 발표되는 자료라 일봉·주봉·월봉만 있습니다.")
                }));
            }
            let data = self.intraday(symbol, &info, &iv).await?;
            let mut bars = arr(get(&data, "bars")).to_vec();
            if let Some(b) = before {
                bars.retain(|x| bt(x) < b);
            }
            let skip = bars.len().saturating_sub(count.trunc() as usize);
            let mut d = data.as_object().cloned().unwrap();
            d.insert("bars".into(), Value::Array(bars.split_off(skip)));
            d.insert("hasMore".into(), Value::Bool(false));
            return Ok(Value::Object(d));
        }
        if !["1d", "1w", "1mo"].contains(&iv.as_str()) {
            return Err(JsErr::new(l("ui.b5ef6287be4d")));
        }
        let history_file = self.root.join(format!("macro-chart-{symbol}.json"));
        let stored = jsjson::read_json(&history_file).filter(|s| truthy(Some(s)));
        let mut data: Map<String, Value> = stored.as_ref().and_then(|s| s.as_object()).cloned().unwrap_or_default();
        let refetch = match &stored {
            None => true,
            Some(s) => now_ms() - f(get(s, "fetchedAt")) > 3600000.0 || (truthy(info.get("cnbc")) && !truthy(get(s, "daily"))),
        };
        if refetch {
            let failure: Option<String> = match self.fetch_daily(symbol, &info, stored.as_ref(), macros).await {
                Ok(d) => {
                    let text = util::stringify(&strip(&Value::Object(d.clone())));
                    let tmp = self.root.join(format!("macro-chart-{symbol}.json.tmp"));
                    let _g = file_lock().lock().unwrap();
                    match jsjson::write_atomic(&history_file, &tmp, &text) {
                        Ok(()) => {
                            data = d;
                            None
                        }
                        Err(e) => Some(e),
                    }
                }
                Err(e) if is_need(&e) => return Err(e),
                Err(e) => Some(e.message),
            };
            if let Some(msg) = failure {
                if stored.is_none() {
                    return Err(JsErr::new(msg));
                }
                data.insert("stale".into(), Value::Bool(true));
                data.insert("error".into(), json!(msg));
            }
        }
        Ok(Self::finish_daily(data, &iv, before, count))
    }

    fn finish_daily(data: Map<String, Value>, iv: &str, before: Option<f64>, count: f64) -> Value {
        let mut bars: Vec<Value> = arr(data.get("bars")).to_vec();
        if iv == "1w" || iv == "1mo" {
            let mut order: Vec<u64> = vec![];
            let mut buckets: HashMap<u64, Value> = HashMap::new();
            for b in &bars {
                let ms = bt(b) * 1000.0;
                let t = if iv == "1mo" {
                    let (y, m, _, _) = ymd_dow(ms);
                    util::days_from_civil(y, m, 1) as f64 * 86400.0
                } else {
                    let (_, _, _, dow) = ymd_dow(ms);
                    ((ms / DAY).floor() - ((dow + 6) % 7) as f64) * 86400.0
                };
                let k = num_key(t);
                match buckets.get_mut(&k) {
                    Some(old) => merge_into(old, b),
                    None => {
                        order.push(k);
                        let mut nb = b.clone();
                        nb.as_object_mut().unwrap().insert("time".into(), num(t));
                        buckets.insert(k, nb);
                    }
                }
            }
            bars = order.iter().map(|k| buckets.remove(k).unwrap()).collect();
        }
        if let Some(b) = before {
            bars.retain(|x| bt(x) < b);
        }
        let more = bars.len() as f64 > count;
        let skip = bars.len().saturating_sub(count.trunc() as usize);
        let mut d = data;
        d.insert("bars".into(), Value::Array(bars.split_off(skip)));
        d.insert("hasMore".into(), Value::Bool(more));
        Value::Object(d)
    }

    async fn fetch_daily(&self, symbol: &str, info: &Map<String, Value>, stored: Option<&Value>, macros: &Macros) -> R<Map<String, Value>> {
        let mut bars: Vec<Value> = vec![];
        let source: Value;
        if let Some(code) = info_str(info, "cnbc") {
            let j = request_json(&format!("https://ts-api.cnbc.com/harmony/app/charts/1Y.json?symbol={}", enc(code))).await?;
            for x in price_bars(&j) {
                let time = (f(get(&x, "tradeTimeinMills")) / 1000.0).floor();
                let (o, h, lo, c) = (f(get(&x, "open")), f(get(&x, "high")), f(get(&x, "low")), f(get(&x, "close")));
                if [time, o, h, lo, c].iter().all(|v| v.is_finite()) && ![0, 6].contains(&ymd_dow(time * 1000.0).3) {
                    bars.push(bar(num(time), o, h, lo, c, 0.0));
                }
            }
            source = json!("CNBC");
            // the last five days take the London-session close the quote uses
            let patch = async {
                let days = cnbc_days(code).await?;
                for b in bars.iter_mut() {
                    let d = day_str(bt(b) * 1000.0)?;
                    if let Some((_, c)) = days.get(&d) {
                        let m = b.as_object_mut().unwrap();
                        let hi = f(m.get("high")).max(*c);
                        let lo = f(m.get("low")).min(*c);
                        m.insert("close".into(), num(*c));
                        m.insert("high".into(), num(hi));
                        m.insert("low".into(), num(lo));
                    }
                }
                Ok::<(), JsErr>(())
            };
            let _ = patch.await;
        } else if let Some(tid) = info_str(info, "treasury") {
            if !macros.has {
                return Err(JsErr::new("macro is not a function"));
            }
            let d = macros.get(tid)?;
            for x in arr(get(&d, "points")) {
                if let Some(v) = fin(get(x, "value")) {
                    bars.push(bar(get(x, "time").cloned().unwrap_or(Value::Null), v, v, v, v, 0.0));
                }
            }
            source = get(&d, "source").cloned().unwrap_or_else(undef);
        } else if truthy(info.get("jp")) {
            let jp = jsjson::to_js_string(info.get("jp").unwrap());
            let a = request_text("https://www.mof.go.jp/english/policy/jgbs/reference/interest_rate/historical/jgbcme_all.csv").await?;
            let b = request_text("https://www.mof.go.jp/english/policy/jgbs/reference/interest_rate/jgbcme.csv").await?;
            let lines = split_lines(&format!("{a}\n{b}"));
            let h = lines.iter().position(|l| has_digit5_10(l));
            let head = h.map(|h| cells(&lines[h])).unwrap_or_default();
            let idx = head.iter().position(|v| year_col(v, &jp)).ok_or_else(|| JsErr::new(l("ui.87de98572be6")))?;
            for line in lines.iter().skip(h.map_or(0, |h| h + 1)) {
                let v = cells(line);
                let dparts: Vec<String> = v[0].split('/').enumerate().map(|(i, x)| if i > 0 { format!("{x:0>2}") } else { x.to_string() }).collect();
                let time = parse_date(&format!("{}T00:00:00Z", dparts.join("-"))) / 1000.0;
                let cell = v.get(idx);
                let c = cell.map_or(f64::NAN, |s| f(Some(&Value::String(s.clone()))));
                if time.is_finite() && cell.map_or(false, |x| x.as_str() != "" && x.as_str() != "-") && c.is_finite() {
                    bars.push(bar(num(time), c, c, c, c, 0.0));
                }
            }
            source = json!(l("ui.e40cf9c9af1c"));
        } else if let Some(kr) = info_str(info, "kr") {
            let year = jsjson::to_js_string(&num(f(Some(&Value::String(kr.to_string())))));
            let latest = korea_rates("").await?;
            let end = parse_date(&format!("{}T00:00:00Z", latest.date));
            bars = stored.map(|s| arr(get(s, "bars")).to_vec()).unwrap_or_default();
            let n = if stored.is_some() { 7 } else { 45 };
            for i in 0..n {
                let ms = end - i as f64 * DAY;
                let dow = ymd_dow(ms).3;
                if dow == 0 || dow == 6 {
                    continue;
                }
                let day = day_str(ms)?;
                if bars.iter().any(|b| bt(b) == ms / 1000.0) {
                    continue;
                }
                let r = if day == latest.date { Ok(latest.clone()) } else { korea_rates(&day.replace('-', "")).await };
                if let Ok(r) = r {
                    if let Ok(v) = parse_korea(&r.xml, &year, &r.date) {
                        let p = f(v.get("price"));
                        bars.push(bar(num(ms / 1000.0), p, p, p, p, 0.0));
                    }
                }
            }
            source = json!(l("ui.d3ac8b195995"));
        } else {
            let y = yahoo_of(symbol, Some(info)).unwrap_or_else(|| "undefined".into());
            let raw = request_json(&format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=10y", enc(&y))).await?;
            let r = chart_result0(&raw)?;
            let v = idx0(opt(opt(r, "indicators"), "quote"));
            let (Some(r), Some(v)) = (r, v) else { return Err(JsErr::new(chart_error(&raw).unwrap_or_else(|| l("ui.d1ed5bf5772a")))) };
            let ts = match get(r, "timestamp") {
                Some(Value::Array(a)) => a.as_slice(),
                _ => return Err(JsErr::new("Cannot read properties of undefined (reading 'length')")),
            };
            check_series(v, ts.len())?;
            for i in 0..ts.len() {
                if let Some((time, o, h, lo, c, vol)) = yahoo_bar(Some(&ts[i]), v, i) {
                    if h >= o.max(c) && lo <= o.min(c) {
                        bars.push(bar(num(time), o, h, lo, c, vol));
                    }
                }
            }
            source = json!(yahoo_source(info));
        }
        // new Map(bars.map(b => [b.time, b])).values(): first position, last value
        let mut order: Vec<u64> = vec![];
        let mut map: HashMap<u64, Value> = HashMap::new();
        for b in bars {
            let k = num_key(bt(&b));
            if !map.contains_key(&k) {
                order.push(k);
            }
            map.insert(k, b);
        }
        let mut bars: Vec<Value> = order.iter().map(|k| map.remove(k).unwrap()).collect();
        sort_bars(&mut bars);
        if bars.is_empty() {
            return Err(JsErr::new(l("ui.d1ed5bf5772a")));
        }
        let mut d = Map::new();
        d.insert("bars".into(), Value::Array(bars));
        d.insert("source".into(), source);
        d.insert("unit".into(), info.get("unit").cloned().unwrap_or_else(undef));
        d.insert("name".into(), info.get("name").cloned().unwrap_or_else(undef));
        d.insert("fetchedAt".into(), num(now_ms()));
        d.insert("daily".into(), json!(1));
        Ok(d)
    }

    // ---- feed delay
    pub async fn feed_delay(&self, args: &Value) -> R<Value> {
        let symbol = {
            let s = get(args, "symbol").filter(|v| truthy(Some(v))).map(jsjson::to_js_string).unwrap_or_default();
            jsjson::trim(&s).to_uppercase()
        };
        if !(1..=20).contains(&symbol.chars().count()) || !symbol.chars().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase() || ".-^=".contains(c)) {
            return Err(JsErr::new("symbol"));
        }
        let exchange = get(args, "exchange");
        let ex = match exchange {
            Some(v) => jsjson::to_js_string(v),
            None => "undefined".into(),
        };
        let key = format!("{ex}:{symbol}");
        if let Some((at, v)) = self.delay.lock().unwrap().get(&key) {
            if now_ms() - at < 12.0 * 3600e3 {
                return Ok(v.clone());
            }
        }
        let info = if ex == "MACRO" && matches!(exchange, Some(Value::String(_))) { info_of(&symbol) } else { None };
        let v: Value;
        if info.as_ref().map_or(false, |i| truthy(i.get("cnbc"))) {
            v = json!({"upTo": 10, "source": "CNBC"});
        } else if info.is_some() && yahoo_of(&symbol, info.as_ref()).is_none() {
            v = json!({"daily": true});
        } else {
            let ys: Vec<String> = if let Some(i) = &info {
                vec![yahoo_of(&symbol, Some(i)).unwrap()]
            } else if symbol.len() == 6 && symbol.as_bytes()[0].is_ascii_digit() && symbol.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()) {
                vec![format!("{symbol}.KS"), format!("{symbol}.KQ")]
            } else {
                vec![symbol.replacen('.', "-", 1)]
            };
            let a = crate::yahoo_auth::crumb().await.map_err(|e| JsErr { message: e.message, code: e.code, status: e.status })?;
            let url = format!("https://query2.finance.yahoo.com/v7/finance/quote?symbols={}&crumb={}", enc(&ys.join(",")), enc(&a.crumb));
            let req = crate::http::Request::get(url).header("User-Agent", crate::yahoo_auth::UA).header("Cookie", a.cookie.clone()).timeout(12000);
            let j: Value = crate::http::send(req).await?.json()?;
            let q = arr(opt(get(&j, "quoteResponse"), "result")).iter().find(|r| fin(get(r, "exchangeDataDelayedBy")).is_some());
            let Some(q) = q else {
                crate::yahoo_auth::reset();
                return Err(JsErr::new("no delay"));
            };
            let qs = get(q, "quoteSourceName").filter(|v| truthy(Some(v))).map(jsjson::to_js_string).unwrap_or_default();
            // /real ?time/i
            let low = qs.to_lowercase();
            let live = low.contains("realtime") || low.contains("real time");
            let name = if live {
                qs.clone()
            } else {
                let a = get(q, "fullExchangeName").filter(|v| truthy(Some(v))).or_else(|| get(q, "exchange").filter(|v| truthy(Some(v))));
                a.map(jsjson::to_js_string).unwrap_or_default()
            };
            v = json!({"minutes": if live { num(0.0) } else { get(q, "exchangeDataDelayedBy").cloned().unwrap() }, "source": format!("Yahoo · {name}")});
        }
        self.delay.lock().unwrap().insert(key, (now_ms(), v.clone()));
        Ok(v)
    }
}
