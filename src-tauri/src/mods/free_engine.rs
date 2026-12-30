//! Port of `free-engine.cjs` (the keyless "Penny" market-data engine: Yahoo, optional Alpaca key, Toss / broker delegates).
//! No IPC channels of its own: a library for the Rust toss-backend (`yahoo_candles`) and, later, broker-backend.
//! `FreeEngine` mirrors the JS class (snake_case names); the JS `delegate` object becomes `Delegate` with
//! `Arc<dyn Fn>` hooks, a broker engine handed out by `delegate.engine(id)` is a `ChildEngine`, and the
//! EventEmitter's `'stream'` event is `on_stream(listener)`. HTTP goes through `penny_core::http`
//! (`PENNY_HTTP_REPLAY` record/replay works).
//!
//! Test channels (only in the headless harness, `ctx.app == None`): `__test:hubfree:engine` (create an engine with fake
//! delegates), `__test:hubfree:call` (call a method), events `__test:hubfree:stream` [id, payload].
//!
//! Differences:
//! - `get(url, {euc})`: the EUC-KR branch is gone (no caller passes it; the Naver source was removed from the JS).
//! - a network failure is "fetch failed" for every cause (undici adds a timeout cause only on abort).
//! - `Date.parse` of `req.before` accepts RFC 3339 instants and `YYYY-MM-DD` (UTC) only; JS also reads looser text forms.
//! - `midnightIso`'s memo table is not kept (jiff is fast enough; results are identical).
//! - the polling loop is not aborted by `stop()`: like the JS (where clearTimeout cannot stop a running pollOnce) it
//!   ends at the next generation check, so late ticks of an in-flight poll still arrive, as in JS.
use super::main_locale::t;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type StreamFn = Arc<dyn Fn(Value) + Send + Sync>;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
pub const SOURCES: [&str; 1] = ["yahoo"];
/// Korean broker engines that can answer 국내
pub const BROKERS: [&str; 6] = ["kis", "kiwoom", "ls", "meritz", "daishin", "kb"];
pub const US_SOURCES: [&str; 3] = ["penny", "yahoo", "alpaca"];
pub const PAGE: usize = 800;
pub const ALPACA: &str = "https://data.alpaca.markets/v2/stocks/";
const CHART: &str = "https://query1.finance.yahoo.com/v8/finance/chart/";
pub const ZONE_KR: &str = "Asia/Seoul";
pub const ZONE_US: &str = "America/New_York";

/// `NAMES` (localized when asked, the JS evaluates it at load)
pub fn names() -> Value {
    json!({"yahoo": t("ui.fed2b42b070d", &[])})
}
/// `KR = /^\d[0-9A-Z]{5}$/`
pub fn is_kr(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
/// `US = /^[A-Z][A-Z0-9.\-]{0,9}$/`
pub fn is_us(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 10 && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}
/// `KR_INDEX = /^KOS(PI|DAQ)$/`
pub fn is_kr_index(s: &str) -> bool {
    s == "KOSPI" || s == "KOSDAQ"
}
/// `YAHOO_INDEX`
pub fn yahoo_index(s: &str) -> Option<&'static str> {
    match s {
        "KOSPI" => Some("^KS11"),
        "KOSDAQ" => Some("^KQ11"),
        _ => None,
    }
}

/// A thrown JS Error: message and the optional `status` the JS attaches.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineError {
    pub message: String,
    pub status: Option<u16>,
}
impl EngineError {
    pub fn new(m: impl Into<String>) -> Self {
        EngineError { message: m.into(), status: None }
    }
    fn with(m: impl Into<String>, status: u16) -> Self {
        EngineError { message: m.into(), status: Some(status) }
    }
}
impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
type R<T> = Result<T, EngineError>;
fn tl(k: &str) -> String {
    t(k, &[])
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlpacaKeys {
    pub key_id: String,
    pub secret: String,
}

/// A broker engine (`delegate.engine(id)`): what FreeEngine calls on it.
pub trait ChildEngine: Send + Sync {
    fn candles(&self, req: Value) -> BoxFut<R<Value>>;
    fn subscribe(&self, symbols: Vec<String>) -> R<()>;
    fn stop(&self) -> R<()>;
    /// `child.on('stream', fn)`
    fn on_stream(&self, f: StreamFn);
}

/// The JS `delegate` object. Every hook is optional like `delegate?.x?.()`.
#[derive(Clone, Default)]
pub struct Delegate {
    pub engine: Option<Arc<dyn Fn(&str) -> Option<Arc<dyn ChildEngine>> + Send + Sync>>,
    /// 'alpaca' | 'toss' | 'yahoo' | None (falsy)
    pub us_history_source: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// saved Alpaca key (a throwing JS hook = None)
    pub alpaca: Option<Arc<dyn Fn() -> Option<AlpacaKeys> + Send + Sync>>,
    pub alpaca_daily_candles: Option<Arc<dyn Fn(Value) -> BoxFut<R<Value>> + Send + Sync>>,
    pub toss_candles: Option<Arc<dyn Fn(Value) -> BoxFut<R<Value>> + Send + Sync>>,
    /// -> [{symbol, lastPrice}, ...]
    pub toss_quotes: Option<Arc<dyn Fn(Vec<String>) -> BoxFut<R<Vec<Value>>> + Send + Sync>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub kr: String,
    pub us: String,
}

/// `yahooCandles(symbol, minute, {range, period1, period2})`; period values only count when finite numbers.
#[derive(Debug, Clone, Default)]
pub struct YahooRange {
    pub range: Option<String>,
    pub period1: Option<f64>,
    pub period2: Option<f64>,
}

type Memo = Arc<tokio::sync::OnceCell<R<Vec<Value>>>>;

struct Inner {
    state: String,
    last_error: String,
    symbols: Vec<String>,
    polled: Option<Vec<String>>,
    attached: Vec<usize>,
}

pub struct FreeEngine {
    pub provider: &'static str,
    pub profile: Profile,
    delegate: Option<Delegate>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    generation: AtomicU64,
    inner: Mutex<Inner>,
    /// insertion-ordered like the JS Map (a re-set key keeps its place); `(key, at, ttl, task)`
    memo: Mutex<Vec<(String, f64, f64, Memo)>>,
    yahoo_kr: Mutex<HashMap<String, String>>,
    listeners: Mutex<Vec<StreamFn>>,
    me: Weak<FreeEngine>,
}

pub fn system_clock() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

// ---------------------------------------------------------------- JS helpers
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}
/// `Date.UTC(y, m - 1, d)` (m is 1-based here; out-of-range months roll over like JS)
fn date_utc(y: f64, m: f64, d: f64) -> f64 {
    if !(y.is_finite() && m.is_finite() && d.is_finite()) {
        return f64::NAN;
    }
    let (y, m0, d) = (y.trunc() as i64, m.trunc() as i64 - 1, d.trunc() as i64);
    let (y, m0) = (y + m0.div_euclid(12), m0.rem_euclid(12));
    (days_from_civil(y, m0 + 1, 1) + d - 1) as f64 * 86_400_000.0
}
/// `new Date(ms).toISOString()`; Err = the RangeError JS throws
pub fn iso(ms: f64) -> R<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return Err(EngineError::new("Invalid time value"));
    }
    let ms = ms.trunc() as i64;
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (y, m, d) = civil_from_days(days);
    let year = if (0..=9999).contains(&y) { format!("{y:04}") } else if y < 0 { format!("-{:06}", -y) } else { format!("+{y:06}") };
    Ok(format!("{year}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000))
}
/// `Date.parse` for RFC 3339 instants and bare `YYYY-MM-DD` (UTC)
pub fn parse_date(s: &str) -> f64 {
    if let Ok(ts) = s.parse::<jiff::Timestamp>() {
        return ts.as_millisecond() as f64;
    }
    if s.len() == 10 {
        if let Ok(d) = s.parse::<jiff::civil::Date>() {
            return date_utc(d.year() as f64, d.month() as f64, d.day() as f64);
        }
    }
    f64::NAN
}
/// encodeURIComponent
pub fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
fn tz(zone: &str) -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get(zone).unwrap_or(jiff::tz::TimeZone::UTC)
}
/// `offsetMs(t, zone)`: the zone's UTC offset at instant t, in ms
fn offset_ms(t: f64, zone: &str) -> f64 {
    if !t.is_finite() {
        return f64::NAN;
    }
    match jiff::Timestamp::from_millisecond(t.floor() as i64) {
        Ok(ts) => tz(zone).to_offset(ts).seconds() as f64 * 1000.0,
        Err(_) => f64::NAN,
    }
}
/// `midnightIso('YYYY-MM-DD', zone)`: ISO instant of that local midnight in the exchange's zone.
pub fn midnight_iso(date: &str, zone: &str) -> R<String> {
    let p: Vec<f64> = date.split('-').map(|x| js_number(&Value::String(x.into()))).collect();
    let (y, m, d) = (p.first().copied().unwrap_or(f64::NAN), p.get(1).copied().unwrap_or(f64::NAN), p.get(2).copied().unwrap_or(f64::NAN));
    let mut tt = date_utc(y, m, d);
    for _ in 0..2 {
        tt = date_utc(y, m, d) - offset_ms(tt, zone);
    }
    iso(tt)
}
/// `new Date(ms).toLocaleDateString('en-CA', {timeZone})` -> 'YYYY-MM-DD' ("Invalid Date" for NaN)
fn local_date(ms: f64, zone: &str) -> String {
    if !ms.is_finite() {
        return "Invalid Date".into();
    }
    match jiff::Timestamp::from_millisecond(ms.floor() as i64) {
        Ok(ts) => ts.to_zoned(tz(zone)).strftime("%Y-%m-%d").to_string(),
        Err(_) => "Invalid Date".into(),
    }
}
/// `Number(v)`
fn js_number(v: &Value) -> f64 {
    super::crypto_backend::js_number(v)
}
/// `Number(x)` where a missing value is `undefined` (NaN)
fn num_opt(v: Option<&Value>) -> f64 {
    v.map(js_number).unwrap_or(f64::NAN)
}
fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(super::market_common::truthy)
}
/// `Number.isFinite(v)`: numbers only
fn finite(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| x.as_f64()).filter(|f| f.is_finite())
}
/// `String(Math.abs(Number(v)))`
fn str_abs(v: f64) -> String {
    js_num_even(v.abs())
}
/// `String(x)` for x >= 0 with ECMAScript's tie rule: when two shortest decimals are equally near, the even last digit
/// wins (jsutil::js_num takes Rust's shortest form, which may pick the odd one: 575.9600219726563 vs JS ...562).
fn js_num_even(x: f64) -> String {
    let s = crate::jsutil::js_num(x);
    if s.contains('e') || !s.contains('.') || !x.is_finite() || x <= 0.0 {
        return s;
    }
    let last = s.as_bytes()[s.len() - 1];
    if (last - b'0') % 2 == 0 {
        return s;
    }
    // exact decimal expansion of x
    let exp = ((x.to_bits() >> 52) & 0x7ff) as i64 - 1075;
    let e = format!("{:.*}", (-exp).max(0) as usize, x);
    let (ei, ef) = e.split_once('.').unwrap_or((&e, ""));
    let (si, sf) = s.split_once('.').unwrap_or((&s, ""));
    let k = sf.len();
    if ei != si || ef.len() <= k {
        return s;
    }
    let half = |rest: &str| rest.starts_with('5') && rest[1..].bytes().all(|b| b == b'0');
    let with_last = |d: u8| {
        let mut b = s.clone().into_bytes();
        let n = b.len();
        b[n - 1] = d;
        String::from_utf8(b).unwrap_or_default()
    };
    // x exactly halfway between s-1 and s (in the last place): JS takes s-1
    let lower = with_last(last - 1);
    if ef[..k] == lower.split_once('.').map(|p| p.1).unwrap_or("")[..] && half(&ef[k..]) && lower.parse::<f64>().ok() == Some(x) {
        return lower;
    }
    // halfway between s and s+1: JS takes s+1
    if last < b'9' && &ef[..k] == sf && half(&ef[k..]) {
        let upper = with_last(last + 1);
        if upper.parse::<f64>().ok() == Some(x) {
            return upper;
        }
    }
    s
}
fn candle(iso: String, o: f64, h: f64, l: f64, c: f64, v: f64, currency: Value) -> Value {
    json!({"timestamp": iso, "openPrice": str_abs(o), "highPrice": str_abs(h), "lowPrice": str_abs(l), "closePrice": str_abs(c), "volume": str_abs(v), "currency": currency})
}
/// `v || 0` then Number
fn vol(v: Option<&Value>) -> f64 {
    if truthy(v) {
        num_opt(v)
    } else {
        0.0
    }
}
fn valid(c: &Value) -> bool {
    let n = |k: &str| num_opt(c.get(k));
    let (o, h, l, cl, v) = (n("openPrice"), n("highPrice"), n("lowPrice"), n("closePrice"), n("volume"));
    [o, h, l, cl, v].iter().all(|x| x.is_finite()) && cl > 0.0 && o > 0.0 && h >= o.max(cl) - 1e-9 && l <= o.min(cl) + 1e-9
}
fn ts_ms(c: &Value) -> f64 {
    parse_date(c.get("timestamp").and_then(|v| v.as_str()).unwrap_or(""))
}
/// `clean(rows)`: valid rows, one per timestamp (the last wins, at the first one's place), sorted by time
pub fn clean(rows: Vec<Value>) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut by: HashMap<String, Value> = HashMap::new();
    for c in rows.into_iter().filter(valid) {
        let k = c.get("timestamp").map(crate::jsutil::js_string).unwrap_or_default();
        if by.insert(k.clone(), c).is_none() {
            order.push(k);
        }
    }
    let mut out: Vec<(f64, Value)> = order.into_iter().filter_map(|k| by.remove(&k)).map(|c| (ts_ms(&c), c)).collect();
    out.sort_by(|a, b| (a.0 - b.0).partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal));
    out.into_iter().map(|x| x.1).collect()
}
fn spread_provider(r: Value) -> Value {
    let mut m = match r {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    m.insert("provider".into(), json!("free"));
    Value::Object(m)
}
fn path<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for k in keys {
        cur = match k.parse::<usize>() {
            Ok(i) if cur.is_array() => cur.get(i)?,
            _ => cur.get(*k)?,
        };
    }
    Some(cur)
}

impl FreeEngine {
    /// `new FreeEngine({profile, clock, delegate})`; profile = `{kr, us}` as JSON (bad values fall back to 'penny').
    pub fn new(profile: &Value, clock: Option<Arc<dyn Fn() -> f64 + Send + Sync>>, delegate: Option<Delegate>) -> Arc<FreeEngine> {
        let s = |k: &str| profile.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let (kr, us) = (s("kr"), s("us"));
        let kr = if BROKERS.contains(&kr.as_str()) || SOURCES.contains(&kr.as_str()) { kr } else { "penny".into() };
        let us = if US_SOURCES.contains(&us.as_str()) { us } else { "penny".into() };
        Arc::new_cyclic(|me| FreeEngine {
            provider: "free",
            profile: Profile { kr, us },
            delegate,
            clock: clock.unwrap_or_else(|| Arc::new(system_clock)),
            generation: AtomicU64::new(0),
            inner: Mutex::new(Inner { state: "idle".into(), last_error: String::new(), symbols: Vec::new(), polled: None, attached: Vec::new() }),
            memo: Mutex::new(Vec::new()),
            yahoo_kr: Mutex::new(HashMap::new()),
            listeners: Mutex::new(Vec::new()),
            me: me.clone(),
        })
    }
    fn now(&self) -> f64 {
        (self.clock)()
    }
    /// `engine.on('stream', fn)`
    pub fn on_stream(&self, f: StreamFn) {
        self.listeners.lock().unwrap().push(f);
    }
    fn emit(&self, payload: Value) {
        let ls: Vec<StreamFn> = self.listeners.lock().unwrap().clone();
        for f in ls {
            f(payload.clone());
        }
    }
    pub fn state(&self) -> String {
        self.inner.lock().unwrap().state.clone()
    }
    pub fn last_error(&self) -> String {
        self.inner.lock().unwrap().last_error.clone()
    }
    pub fn symbols(&self) -> Vec<String> {
        self.inner.lock().unwrap().symbols.clone()
    }
    pub async fn access_token(&self) -> String {
        "none".into()
    }
    /// `redact(text)`: first 400 UTF-16 units of the message
    pub fn redact(&self, text: &str) -> String {
        crate::jsutil::slice16(text, 400)
    }
    pub fn source(&self, symbol: &str) -> String {
        if is_kr_index(symbol) {
            return "yahoo".into();
        }
        if is_kr(symbol) {
            return if BROKERS.contains(&self.profile.kr.as_str()) { "broker" } else { "yahoo" }.into();
        }
        if let Some(s) = self.delegate.as_ref().and_then(|d| d.us_history_source.as_ref()).and_then(|f| f()).filter(|s| !s.is_empty()) {
            return s;
        }
        if self.profile.us == "alpaca" && self.alpaca_keys().is_some() { "alpaca" } else { "yahoo" }.into()
    }
    pub fn alpaca_keys(&self) -> Option<AlpacaKeys> {
        self.delegate.as_ref().and_then(|d| d.alpaca.as_ref()).and_then(|f| f())
    }
    pub async fn alpaca_get(&self, path_and_query: &str) -> R<Value> {
        let k = self.alpaca_keys().ok_or_else(|| EngineError::new(tl("ui.402c16e7cba4")))?;
        let req = penny_core::http::Request::get(format!("{ALPACA}{path_and_query}"))
            .header("APCA-API-KEY-ID", k.key_id)
            .header("APCA-API-SECRET-KEY", k.secret)
            .header("accept", "application/json")
            .timeout(15000);
        let res = penny_core::http::send(req).await.map_err(net_error)?;
        let json: Value = serde_json::from_slice(&res.body).unwrap_or_else(|_| json!({}));
        if !res.ok() {
            if json.is_null() {
                return Err(EngineError::new("Cannot read properties of null (reading 'message')"));
            }
            let m = json.get("message").filter(|m| super::market_common::truthy(m));
            let tail = m.map(|m| format!(" · {}", crate::jsutil::slice16(&crate::jsutil::js_string(m), 120))).unwrap_or_default();
            return Err(EngineError::new(format!("{}{}{}", tl("ui.3190f892abf2"), res.status, tail)));
        }
        Ok(json)
    }
    pub async fn alpaca_candles(&self, symbol: &str, minute: bool) -> R<Vec<Value>> {
        let now = self.now();
        let mut rows = Vec::new();
        let mut token: Option<String> = None;
        // 1분봉: IEX feed (free plan, real time) for the last 7 days; 일봉: SIP (free plan serves it up to 15 minutes ago).
        let q: Vec<(&str, String)> = if minute {
            vec![("timeframe", "1Min".into()), ("feed", "iex".into()), ("start", iso(now - 7.0 * 86_400_000.0)?)]
        } else {
            vec![("timeframe", "1Day".into()), ("feed", "sip".into()), ("start", "2016-01-01T00:00:00Z".into()), ("end", iso(now - 16.0 * 60000.0)?)]
        };
        for _ in 0..5 {
            let mut params = q.clone();
            params.push(("adjustment", "all".into()));
            params.push(("limit", "10000".into()));
            if let Some(tk) = &token {
                params.push(("page_token", tk.clone()));
            }
            let r = self.alpaca_get(&format!("{}/bars?{}", enc(symbol), penny_core::http::query(&params))).await?;
            if let Some(bars) = r.get("bars").filter(|b| super::market_common::truthy(b)).and_then(|b| b.as_array()) {
                for b in bars {
                    let tt = parse_date(&b.get("t").map(crate::jsutil::js_string).unwrap_or_else(|| "undefined".into()));
                    let g = |k: &str| num_opt(b.get(k));
                    let at = if minute { iso(tt + 60000.0)? } else { midnight_iso(&local_date(tt, ZONE_US), ZONE_US)? };
                    rows.push(candle(at, g("o"), g("h"), g("l"), g("c"), vol(b.get("v")), json!("USD")));
                }
            }
            token = r.get("next_page_token").filter(|v| super::market_common::truthy(v)).map(crate::jsutil::js_string);
            if token.is_none() {
                break;
            }
        }
        if rows.is_empty() {
            return Err(EngineError::new(tl("ui.d66efaffc5c4")));
        }
        Ok(clean(rows))
    }
    /// `child()`: the broker engine for Korean symbols; its stream events are re-emitted with provider 'free'.
    pub fn child(&self) -> R<Arc<dyn ChildEngine>> {
        let child = self.delegate.as_ref().and_then(|d| d.engine.as_ref()).and_then(|f| f(&self.profile.kr)).ok_or_else(|| EngineError::new(tl("ui.7116e68bff47")))?;
        let id = Arc::as_ptr(&child) as *const () as usize;
        let fresh = {
            let mut i = self.inner.lock().unwrap();
            if i.attached.contains(&id) {
                false
            } else {
                i.attached.push(id);
                true
            }
        };
        if fresh {
            let me = self.me.clone();
            child.on_stream(Arc::new(move |p: Value| {
                if let Some(me) = me.upgrade() {
                    me.emit(spread_provider(p));
                }
            }));
        }
        Ok(child)
    }

    // ---------------------------------------------------------------- HTTP
    pub async fn get(&self, url: &str) -> R<Value> {
        let req = penny_core::http::Request::get(url)
            .header("User-Agent", UA)
            .header("Accept", "application/json,text/plain,*/*")
            .header("Accept-Language", "ko-KR,ko;q=0.9,en;q=0.8")
            .timeout(15000);
        let res = penny_core::http::send(req).await.map_err(net_error)?;
        if !res.ok() {
            let s = res.status;
            let m = if s == 404 || s == 409 { tl("ui.df4e7355c417") } else if s == 429 { tl("ui.5b96593d69df") } else { format!("{}{}", tl("ui.85496329ae8c"), s) };
            return Err(EngineError::with(m, s));
        }
        // TextDecoder('utf-8'): invalid bytes -> U+FFFD, a leading BOM is dropped
        let text = String::from_utf8_lossy(&res.body);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        serde_json::from_str(text).map_err(|_| EngineError::new(tl("ui.d2370d8d0e61")))
    }
    /// `memoized(key, ttl, load)`: one shared task per key for ttl ms; a failed task is forgotten.
    async fn memoized<F, Fut>(&self, key: &str, ttl: f64, load: F) -> R<Vec<Value>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = R<Vec<Value>>>,
    {
        let now = self.now();
        let cell: Memo = {
            let mut m = self.memo.lock().unwrap();
            // An expired, finished entry of another key would only be replaced when asked for again: drop it now so
            // its candles are not held until 80 newer keys push it out (memory only; answers are the same).
            m.retain(|e| e.0 == key || now - e.1 < e.2 || !e.3.initialized());
            match m.iter_mut().find(|e| e.0 == key) {
                Some(e) if now - e.1 < ttl => e.3.clone(),
                Some(e) => {
                    e.1 = now;
                    e.2 = ttl;
                    e.3 = Arc::new(tokio::sync::OnceCell::new());
                    e.3.clone()
                }
                None => {
                    let c: Memo = Arc::new(tokio::sync::OnceCell::new());
                    m.push((key.to_string(), now, ttl, c.clone()));
                    while m.len() > 80 {
                        m.remove(0);
                    }
                    c
                }
            }
        };
        let r = cell.get_or_init(load).await.clone();
        if r.is_err() {
            let mut m = self.memo.lock().unwrap();
            if let Some(i) = m.iter().position(|e| e.0 == key && Arc::ptr_eq(&e.3, &cell)) {
                m.remove(i);
            }
        }
        r
    }

    // ---------------------------------------------------------------- Yahoo
    pub async fn yahoo_symbol(&self, symbol: &str) -> R<String> {
        if let Some(y) = yahoo_index(symbol) {
            return Ok(y.into());
        }
        if !is_kr(symbol) {
            return Ok(symbol.replace('.', "-"));
        }
        if let Some(y) = self.yahoo_kr.lock().unwrap().get(symbol) {
            return Ok(y.clone());
        }
        for suffix in [".KS", ".KQ"] {
            if let Ok(r) = self.get(&format!("{CHART}{symbol}{suffix}?interval=1d&range=5d")).await {
                let len = path(&r, &["chart", "result", "0", "timestamp"]).map(|ts| match ts {
                    Value::Array(a) => a.len(),
                    Value::String(s) => crate::jsutil::len16(s),
                    _ => 0,
                });
                if len.unwrap_or(0) > 0 {
                    let y = format!("{symbol}{suffix}");
                    self.yahoo_kr.lock().unwrap().insert(symbol.into(), y.clone());
                    return Ok(y);
                }
            }
        }
        Err(EngineError::new(tl("ui.4c4015175dd3")))
    }
    /// Daily: range ('1mo'…), period1/period2 (unix seconds: a gap request) or, with neither, the whole history (period1=0).
    /// Never range=max: Yahoo thins it to roughly monthly points.
    pub async fn yahoo_candles(&self, symbol: &str, minute: bool, opt: YahooRange) -> R<Vec<Value>> {
        let ys = self.yahoo_symbol(symbol).await?;
        let kr = is_kr(symbol) || is_kr_index(symbol);
        let now_s = (self.now() / 1000.0).floor();
        let span = opt.period1.filter(|p| p.is_finite()).map(|p1| {
            let p2 = opt.period2.filter(|p| p.is_finite()).map(f64::floor).unwrap_or(now_s);
            format!("1d&period1={}&period2={}&includePrePost=false", crate::jsutil::js_num(p1.floor().max(0.0)), crate::jsutil::js_num(p2))
        });
        let q = if minute {
            "1m&range=7d&includePrePost=false".to_string()
        } else if let Some(s) = &span {
            s.clone()
        } else if let Some(r) = opt.range.as_ref().filter(|r| !r.is_empty()) {
            format!("1d&range={}&includePrePost=false", enc(r))
        } else {
            format!("1d&period1=0&period2={}", crate::jsutil::js_num(now_s))
        };
        let r = self.get(&format!("{CHART}{}?interval={q}", enc(&ys))).await?;
        let res = path(&r, &["chart", "result", "0"]).filter(|v| super::market_common::truthy(v));
        // 3.2.101: a gap request over days with no bar yet comes back without timestamps: nothing new, not an error.
        // No result at all = Yahoo has no such series: permanent (404).
        let ts = res.and_then(|x| x.get("timestamp")).filter(|v| super::market_common::truthy(v));
        if res.is_some() && ts.is_none() && span.is_some() {
            return Ok(Vec::new());
        }
        let (Some(res), Some(ts)) = (res, ts) else {
            let d = path(&r, &["chart", "error", "description"]).filter(|v| super::market_common::truthy(v));
            return Err(EngineError::with(d.map(crate::jsutil::js_string).unwrap_or_else(|| tl("ui.39db2835e741")), 404));
        };
        let Some(ts) = ts.as_array() else {
            return Err(EngineError::new("res.timestamp.forEach is not a function"));
        };
        let empty = json!({});
        let q = path(res, &["indicators", "quote", "0"]).filter(|v| super::market_common::truthy(v)).unwrap_or(&empty);
        let off = {
            let o = num_opt(path(res, &["meta", "gmtoffset"]));
            if o.is_nan() || o == 0.0 { 0.0 } else { o }
        };
        let cur = path(res, &["meta", "currency"]).filter(|v| super::market_common::truthy(v)).cloned().unwrap_or_else(|| json!(if kr { "KRW" } else { "USD" }));
        let zone = if kr { ZONE_KR } else { ZONE_US };
        let mut rows = Vec::new();
        for (i, tv) in ts.iter().enumerate() {
            let at = |k: &str| q.get(k).and_then(|a| a.as_array()).and_then(|a| a.get(i));
            let (Some(o), Some(h), Some(l), Some(c)) = (finite(at("open")), finite(at("high")), finite(at("low")), finite(at("close"))) else { continue };
            // `t + 60`: null counts as 0; other non-numbers make an invalid date (RangeError)
            let tn = match tv {
                Value::Null => 0.0,
                Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                _ => f64::NAN,
            };
            let stamp = if minute { iso((tn + 60.0) * 1000.0)? } else { midnight_iso(&iso((tn + off) * 1000.0)?[..10], zone)? };
            rows.push(candle(stamp, o, h, l, c, vol(at("volume")), cur.clone()));
        }
        Ok(clean(rows))
    }

    // ---------------------------------------------------------------- candles
    pub async fn load(&self, symbol: &str, minute: bool) -> R<Vec<Value>> {
        let src = self.source(symbol);
        let key = format!("{symbol}|{}|{src}", if minute { "1m" } else { "1d" });
        let ttl = if minute { 15000.0 } else { 300000.0 };
        self.memoized(&key, ttl, || async move {
            match src.as_str() {
                "alpaca" => self.alpaca_candles(symbol, minute).await,
                "toss" => {
                    let f = self.delegate.as_ref().and_then(|d| d.toss_candles.clone()).ok_or_else(|| EngineError::new("this.delegate.tossCandles is not a function"))?;
                    let r = f(json!({"symbol": symbol, "interval": if minute { "1m" } else { "1d" }})).await?;
                    match r.get("candles") {
                        Some(Value::Array(a)) => Ok(a.clone()),
                        _ => Err(EngineError::new("Cannot read properties of undefined (reading 'filter')")),
                    }
                }
                _ => self.yahoo_candles(symbol, minute, YahooRange::default()).await,
            }
        })
        .await
    }

    /// `candles({symbol, interval:'1m'|'1d', before?})` -> `{candles, nextBefore, provider:'free'}` (800 per page)
    pub async fn candles(&self, req: &Value) -> R<Value> {
        let symbol = req.get("symbol").filter(|v| super::market_common::truthy(v)).map(crate::jsutil::js_string).unwrap_or_default().to_uppercase();
        if !is_kr(&symbol) && !is_us(&symbol) {
            return Err(EngineError::new(tl("ui.5b82b8d45349")));
        }
        let interval = req.get("interval").and_then(|v| v.as_str()).unwrap_or("");
        let before_v = req.get("before").filter(|v| super::market_common::truthy(v));
        let before = before_v.map(|b| parse_date(&crate::jsutil::js_string(b)));
        if !["1m", "1d"].contains(&interval) || before.is_some_and(|b| !b.is_finite()) {
            return Err(EngineError::new(tl("ui.407e0e5f825c")));
        }
        let with_symbol = || {
            let mut m = req.as_object().cloned().unwrap_or_default();
            m.insert("symbol".into(), json!(symbol));
            Value::Object(m)
        };
        let source = self.source(&symbol);
        if source == "alpaca" && interval == "1d" {
            if let Some(f) = self.delegate.as_ref().and_then(|d| d.alpaca_daily_candles.clone()) {
                return Ok(spread_provider(f(with_symbol()).await?));
            }
        }
        if source == "toss" {
            let f = self.delegate.as_ref().and_then(|d| d.toss_candles.clone()).ok_or_else(|| EngineError::new("this.delegate.tossCandles is not a function"))?;
            return Ok(spread_provider(f(with_symbol()).await?));
        }
        if source == "broker" {
            let r = self.child()?.candles(req.clone()).await?;
            return Ok(spread_provider(r));
        }
        let all = self.load(&symbol, interval == "1m").await?;
        let b = before.unwrap_or(f64::INFINITY);
        let upto: Vec<&Value> = all.iter().filter(|c| ts_ms(c) <= b).collect();
        let page: Vec<Value> = upto[upto.len().saturating_sub(PAGE)..].iter().map(|c| (*c).clone()).collect();
        if b.is_finite() && !all.is_empty() && upto.is_empty() {
            return Err(EngineError::new(tl("ui.1bcfcde2454f")));
        }
        let next_before = if upto.len() > page.len() { json!(iso(ts_ms(&page[0]) - 1.0)?) } else { Value::Null };
        Ok(json!({"candles": page, "nextBefore": next_before, "provider": "free"}))
    }

    // ---------------------------------------------------------------- live prices (polling)
    /// Minutes the prices of the watched symbols are late: Yahoo shows Korean prices 20 minutes late.
    pub fn delay_minutes(&self) -> i64 {
        let syms = self.symbols();
        syms.iter().map(|s| if is_kr(s) && self.source(s) == "yahoo" { 20 } else { 0 }).max().unwrap_or(0).max(0)
    }
    /// Any watched symbol on Yahoo (the keyless default) is shown as 지연.
    pub fn delayed(&self) -> bool {
        self.symbols().iter().any(|s| self.source(s) == "yahoo")
    }
    pub fn state_event(&self, state: &str, error: &str) {
        {
            let mut i = self.inner.lock().unwrap();
            i.state = state.into();
            i.last_error = error.into();
        }
        self.emit(json!({"type": "state", "state": state, "error": self.redact(error), "provider": "free", "delay": self.delay_minutes(), "delayed": self.delayed()}));
    }
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.lock().unwrap().state = "idle".into();
        if BROKERS.contains(&self.profile.kr.as_str()) {
            // the broker engine may not exist yet
            if let Ok(c) = self.child() {
                let _ = c.stop();
            }
        }
    }
    pub fn subscribe(&self, symbols: &[String]) -> R<()> {
        let mut next: Vec<String> = Vec::new();
        for s in symbols.iter().map(|s| s.to_uppercase()) {
            if !next.contains(&s) {
                next.push(s);
            }
        }
        next.retain(|s| is_kr(s) || is_us(s));
        next.sort();
        next.truncate(30);
        {
            let i = self.inner.lock().unwrap();
            if next == i.symbols && (i.state == "polling" || i.state == "connected") {
                return Ok(());
            }
        }
        self.stop();
        self.inner.lock().unwrap().symbols = next.clone();
        if next.is_empty() {
            self.state_event("idle", "");
            return Ok(());
        }
        let broker_kr: Vec<String> = if BROKERS.contains(&self.profile.kr.as_str()) { next.iter().filter(|s| is_kr(s)).cloned().collect() } else { Vec::new() };
        if !broker_kr.is_empty() {
            self.child()?.subscribe(broker_kr.clone())?;
        }
        let polled: Vec<String> = next.into_iter().filter(|s| !broker_kr.contains(s)).collect();
        let run = !polled.is_empty();
        self.inner.lock().unwrap().polled = Some(polled);
        if run {
            self.run();
        }
        Ok(())
    }
    fn run(&self) {
        let g = self.generation.load(Ordering::SeqCst);
        self.state_event("polling", "");
        let Some(me) = self.me.upgrade() else { return };
        tokio::spawn(async move {
            let mut n = 0u64;
            loop {
                if g != me.generation.load(Ordering::SeqCst) {
                    return;
                }
                match me.poll_once().await {
                    Ok(()) => {
                        n += 1;
                        if n % 3 == 0 && g == me.generation.load(Ordering::SeqCst) {
                            me.emit(json!({"type": "resync", "provider": "free"}));
                        }
                        me.state_event("polling", "");
                    }
                    Err(e) => {
                        if g == me.generation.load(Ordering::SeqCst) {
                            me.state_event("polling", &e.message);
                        }
                    }
                }
                if g != me.generation.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(7000)).await;
            }
        });
    }
    /// `at`: when the price was traded (ms; Yahoo meta.regularMarketTime). The poll time put the last close, polled before the
    /// next open, on a new day (KOSPI daily chart: a flat 0-volume bar dated today). A missing or future time = now.
    pub fn tick(&self, symbol: &str, price: f64, volume: f64, at: f64) {
        if !price.is_finite() || price <= 0.0 {
            return;
        }
        let now = self.now();
        let time = if at.is_finite() && at > 0.0 && at <= now { at } else { now };
        let Ok(ts) = iso(time) else { return };
        let volume = if volume.is_finite() && volume > 0.0 { volume } else { 0.0 };
        self.emit(json!({"type": "message", "provider": "free", "topic": format!("trade:{}:{symbol}", if is_kr(symbol) { "KR" } else { "US" }), "data": {"symbol": symbol, "price": price, "volume": volume, "timestamp": ts}}));
    }
    pub async fn poll_once(&self) -> R<()> {
        let list = {
            let i = self.inner.lock().unwrap();
            i.polled.clone().unwrap_or_else(|| i.symbols.clone())
        };
        let yahoo: Vec<String> = list.iter().filter(|s| self.source(s) == "yahoo").cloned().collect();
        let alp: Vec<String> = list.iter().filter(|s| self.source(s) == "alpaca").cloned().collect();
        let toss: Vec<String> = list.iter().filter(|s| self.source(s) == "toss").cloned().collect();
        let mut jobs: Vec<BoxFut<R<()>>> = Vec::new();
        let Some(me) = self.me.upgrade() else { return Ok(()) };
        for s in yahoo {
            let me = me.clone();
            jobs.push(Box::pin(async move {
                let ys = me.yahoo_symbol(&s).await?;
                let r = me.get(&format!("{CHART}{}?interval=1m&range=1d", enc(&ys))).await?;
                let meta = path(&r, &["chart", "result", "0", "meta"]);
                me.tick(&s, num_opt(meta.and_then(|m| m.get("regularMarketPrice"))), 0.0, num_opt(meta.and_then(|m| m.get("regularMarketTime"))) * 1000.0);
                Ok(())
            }));
        }
        if !alp.is_empty() {
            let me = me.clone();
            jobs.push(Box::pin(async move {
                let r = me.alpaca_get(&format!("trades/latest?feed=iex&symbols={}", enc(&alp.join(",")))).await?;
                for s in &alp {
                    me.tick(s, num_opt(path(&r, &["trades", s, "p"])), 0.0, f64::NAN);
                }
                Ok(())
            }));
        }
        if !toss.is_empty() {
            let me = me.clone();
            jobs.push(Box::pin(async move {
                let f = me.delegate.as_ref().and_then(|d| d.toss_quotes.clone()).ok_or_else(|| EngineError::new("this.delegate.tossQuotes is not a function"))?;
                for q in f(toss).await? {
                    let sym = q.get("symbol").map(crate::jsutil::js_string).unwrap_or_else(|| "undefined".into());
                    me.tick(&sym, num_opt(q.get("lastPrice")), 0.0, f64::NAN);
                }
                Ok(())
            }));
        }
        let results = futures_util::future::join_all(jobs).await;
        let bad = results.iter().find_map(|r| r.as_ref().err().cloned());
        if let Some(b) = bad {
            if results.iter().all(|r| r.is_err()) {
                return Err(b);
            }
        }
        Ok(())
    }
}

fn net_error(e: impl std::fmt::Display) -> EngineError {
    let s = e.to_string();
    EngineError::new(if s.starts_with("replay:") { s } else { "fetch failed".into() })
}

// ---------------------------------------------------------------- contract-test channels (headless harness only)
mod test_channels {
    use super::*;
    use crate::ipc::{Ctx, Router};

    struct FakeChild {
        listeners: Mutex<Vec<StreamFn>>,
    }
    impl FakeChild {
        fn emit(&self, p: Value) {
            for f in self.listeners.lock().unwrap().clone() {
                f(p.clone());
            }
        }
    }
    impl ChildEngine for FakeChild {
        fn candles(&self, req: Value) -> BoxFut<R<Value>> {
            Box::pin(async move { Ok(json!({"candles": [], "nextBefore": null, "provider": "kis", "echo": req.get("symbol").cloned().unwrap_or(Value::Null)})) })
        }
        fn subscribe(&self, symbols: Vec<String>) -> R<()> {
            self.emit(json!({"type": "message", "provider": "kis", "topic": "sub", "data": {"symbols": symbols}}));
            Ok(())
        }
        fn stop(&self) -> R<()> {
            self.emit(json!({"type": "state", "state": "idle", "provider": "kis"}));
            Ok(())
        }
        fn on_stream(&self, f: StreamFn) {
            self.listeners.lock().unwrap().push(f);
        }
    }

    struct Entry {
        engine: Arc<FreeEngine>,
        clock: Arc<Mutex<f64>>,
    }
    static ENGINES: std::sync::OnceLock<Mutex<HashMap<String, Arc<Entry>>>> = std::sync::OnceLock::new();
    fn engines() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Entry>>> {
        ENGINES.get_or_init(Default::default).lock().unwrap()
    }
    fn fixed<T: Clone + Send + 'static>(v: T) -> BoxFut<R<T>> {
        Box::pin(async move { Ok(v) })
    }
    fn err_json(e: &EngineError) -> Value {
        let mut m = json!({"message": e.message});
        if let Some(s) = e.status {
            m["status"] = json!(s);
        }
        m
    }
    fn out(r: R<Value>) -> Value {
        match r {
            Ok(v) => json!({"ok": true, "value": crate::ipc::wrap(v)}),
            Err(e) => json!({"ok": false, "error": err_json(&e)}),
        }
    }

    /// `__test:hubfree:engine` {id, profile, clock, delegate:{usHistorySource, alpaca:{keyId,secret}, engine:true,
    /// tossCandles, tossQuotes, alpacaDailyCandles}} (fixed answers); `__test:hubfree:call` {id, method, args}.
    pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
        r.handle("__test:hubfree:engine", |c| async move {
            let p = crate::ipc::unwrap(c.arg(0).clone());
            let id = p["id"].as_str().unwrap_or("").to_string();
            let clock = Arc::new(Mutex::new(p["clock"].as_f64().unwrap_or(0.0)));
            let d = &p["delegate"];
            let delegate = if d.is_object() {
                let mut dl = Delegate::default();
                if let Some(s) = d.get("usHistorySource") {
                    let s = s.as_str().map(String::from);
                    dl.us_history_source = Some(Arc::new(move || s.clone()));
                }
                if let Some(a) = d.get("alpaca") {
                    let k = a.get("keyId").map(|_| AlpacaKeys { key_id: a["keyId"].as_str().unwrap_or("").into(), secret: a["secret"].as_str().unwrap_or("").into() });
                    dl.alpaca = Some(Arc::new(move || k.clone()));
                }
                if d.get("engine").and_then(|v| v.as_bool()) == Some(true) {
                    let child: Arc<dyn ChildEngine> = Arc::new(FakeChild { listeners: Mutex::new(Vec::new()) });
                    dl.engine = Some(Arc::new(move |_id: &str| Some(child.clone())));
                }
                if let Some(v) = d.get("tossCandles").cloned() {
                    dl.toss_candles = Some(Arc::new(move |req: Value| {
                        let mut v = v.clone();
                        v["req"] = req;
                        fixed(v)
                    }));
                }
                if let Some(v) = d.get("alpacaDailyCandles").cloned() {
                    dl.alpaca_daily_candles = Some(Arc::new(move |req: Value| {
                        let mut v = v.clone();
                        v["req"] = req;
                        fixed(v)
                    }));
                }
                if let Some(v) = d.get("tossQuotes").cloned() {
                    dl.toss_quotes = Some(Arc::new(move |_s: Vec<String>| fixed(v.as_array().cloned().unwrap_or_default())));
                }
                Some(dl)
            } else {
                None
            };
            let ck = clock.clone();
            let e = FreeEngine::new(&p["profile"], Some(Arc::new(move || *ck.lock().unwrap())), delegate);
            let (ctx, win, id2) = (c.ctx.clone(), c.win, id.clone());
            e.on_stream(Arc::new(move |payload: Value| ctx.emit(win, "__test:hubfree:stream", vec![json!(id2), crate::ipc::wrap(payload)])));
            let profile = json!({"kr": e.profile.kr, "us": e.profile.us});
            let e2 = e.clone();
            engines().insert(id, Arc::new(Entry { engine: e, clock }));
            Ok(json!({"provider": e2.provider, "profile": profile}))
        });
        r.handle("__test:hubfree:call", |c| async move {
            let p = crate::ipc::unwrap(c.arg(0).clone());
            let Some(en) = engines().get(p["id"].as_str().unwrap_or("")).cloned() else { return Err(crate::ipc::err("no engine")) };
            let e = &en.engine;
            let a = |i: usize| p["args"].get(i).cloned().unwrap_or(Value::Null);
            let s = |i: usize| a(i).as_str().unwrap_or("").to_string();
            Ok(out(match p["method"].as_str().unwrap_or("") {
                "setClock" => {
                    *en.clock.lock().unwrap() = a(0).as_f64().unwrap_or(0.0);
                    Ok(Value::Null)
                }
                "yahooSymbol" => e.yahoo_symbol(&s(0)).await.map(Value::String),
                "yahooCandles" => {
                    let o = a(2);
                    let opt = YahooRange { range: o.get("range").and_then(|v| v.as_str()).map(String::from), period1: o.get("period1").and_then(|v| v.as_f64()), period2: o.get("period2").and_then(|v| v.as_f64()) };
                    e.yahoo_candles(&s(0), a(1).as_bool().unwrap_or(false), opt).await.map(Value::Array)
                }
                "alpacaCandles" => e.alpaca_candles(&s(0), a(1).as_bool().unwrap_or(false)).await.map(Value::Array),
                "candles" => e.candles(&a(0)).await,
                "pollOnce" => e.poll_once().await.map(|_| Value::Null),
                "subscribe" => {
                    let list: Vec<String> = a(0).as_array().map(|v| v.iter().map(crate::jsutil::js_string).collect()).unwrap_or_default();
                    e.subscribe(&list).map(|_| Value::Null)
                }
                "stop" => {
                    e.stop();
                    Ok(Value::Null)
                }
                "source" => Ok(json!(e.source(&s(0)))),
                "delayMinutes" => Ok(json!(e.delay_minutes())),
                "delayed" => Ok(json!(e.delayed())),
                "accessToken" => Ok(json!(e.access_token().await)),
                "redact" => Ok(json!(e.redact(&s(0)))),
                "state" => Ok(json!({"state": e.state(), "symbols": e.symbols(), "lastError": e.last_error()})),
                "midnightIso" => midnight_iso(&s(0), &s(1)).map(Value::String),
                "constants" => {
                    let kr: Vec<bool> = ["005930", "0001A0", "5930", "A05930", "KOSPI"].iter().map(|x| is_kr(x)).collect();
                    let us: Vec<bool> = ["AAPL", "BRK.B", "BF-B", "aapl", "ABCDEFGHIJK", "A1234567890"].iter().map(|x| is_us(x)).collect();
                    Ok(json!({"SOURCES": SOURCES, "BROKERS": BROKERS, "NAMES": names(), "KR": kr, "US": us}))
                }
                m => Err(EngineError::new(format!("unknown method {m}"))),
            }))
        });
    }
}

pub fn register(r: &mut crate::ipc::Router, ctx: &Arc<crate::ipc::Ctx>) {
    if ctx.app.is_none() {
        test_channels::register(r, ctx);
    }
}
