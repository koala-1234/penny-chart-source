//! Port of previous-close.cjs: the baseline of the watch list's change % (previous close), per symbol and market day.
//! US: Yahoo daily bars (the session right before the day). KR: Naver's base price (KRX official), else Yahoo .KS/.KQ.
//! The IPC handlers (quotes:previousClose, quotes:lastSession) stay in the proxy; their batch bodies (4 parallel workers) are here.
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[path = "mkt_util.rs"]
mod util;
#[path = "prefs_jsjson.rs"]
mod jsjson;
pub use util::JsErr;
use util::{day_of, enc, f, fetch_json, iso, now_ms, parse_date, Flight};

const OK_FOR: f64 = 864e5 * 20.0;
const MISS_FOR: f64 = 10.0 * 60e3;
const SESSION_FOR: f64 = 3.0 * 60e3;
const PARALLEL: usize = 4;

/// Insertion-ordered cache that drops its oldest key past `max` (a JS Map with `delete(keys().next().value)`).
struct Lru<V> {
    map: HashMap<String, V>,
    order: VecDeque<String>,
    max: usize,
}
impl<V: Clone> Lru<V> {
    fn new(max: usize) -> Self {
        Lru { map: HashMap::new(), order: VecDeque::new(), max }
    }
    fn get(&self, k: &str) -> Option<V> {
        self.map.get(k).cloned()
    }
    fn set(&mut self, k: &str, v: V) {
        if self.map.insert(k.to_string(), v).is_none() {
            self.order.push_back(k.to_string());
        }
        if self.map.len() > self.max {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

type One = (f64, Option<Value>);
fn cache() -> &'static Mutex<Lru<One>> {
    static C: OnceLock<Mutex<Lru<One>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(Lru::new(5000)))
}
fn session_cache() -> &'static Mutex<Lru<One>> {
    static C: OnceLock<Mutex<Lru<One>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(Lru::new(2000)))
}
fn flight() -> &'static Flight<Result<Option<Value>, JsErr>> {
    static F: OnceLock<Flight<Result<Option<Value>, JsErr>>> = OnceLock::new();
    F.get_or_init(Flight::new)
}

async fn request(url: &str) -> Result<Value, JsErr> {
    fetch_json(url, &[("User-Agent", "Mozilla/5.0")], 12000).await
}

/// /^\d[0-9A-Z]{5}$/
pub fn korean(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
/// /^[A-Z][A-Z0-9.\-]{0,9}$/
fn us_ticker(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=10).contains(&b.len()) && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}

/// Number(String(v ?? '').replace(/,/g, ''))
fn number(v: Option<&Value>) -> f64 {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => jsjson::to_js_string(x),
    };
    jsjson::to_number(Some(&Value::String(s.replace(',', ""))))
}
fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    jsjson::get(v, k)
}
/// String(v || '')
fn or_empty(v: Option<&Value>) -> String {
    if jsjson::truthy(v) { jsjson::to_js_string(v.unwrap()) } else { String::new() }
}
fn chart_result(j: &Value) -> Option<&Value> {
    get(j, "chart").and_then(|c| get(c, "result")).and_then(|r| r.as_array()).and_then(|a| a.first())
}
fn finite(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        _ => None,
    }
}

/// Naver's own last trade time decides the session: its base price is only used for that day's quote
pub async fn from_naver(symbol: &str, day: &str) -> Option<Value> {
    let j = request(&format!("https://m.stock.naver.com/api/stock/{}/basic", enc(symbol))).await.ok()?;
    let price = number(get(&j, "closePrice"));
    let change = number(get(&j, "compareToPreviousClosePrice"));
    let session = jsjson::slice_utf16(&or_empty(get(&j, "localTradedAt")), 10);
    if session != day || !(price > 0.0) || !change.is_finite() || !(price - change > 0.0) {
        return None;
    }
    Some(json!({"close": jsjson::num(price - change), "closeDay": "", "source": "naver", "name": symbol}))
}

/// the exchange's date of Yahoo timestamp t (+ gmtoffset): Err when t is not a number (JS toISOString RangeError)
fn bar_day(t: Option<&Value>, offset: f64) -> Result<String, JsErr> {
    // t[i] + offset: null counts as 0 like in JS; undefined or text gives NaN
    let secs = match t {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => *b as u8 as f64,
        _ => f64::NAN,
    };
    Ok(day_of((secs + offset) * 1000.0)?)
}

pub async fn from_yahoo(symbol: &str, day: &str) -> Result<Option<Value>, JsErr> {
    let names: Vec<String> = if korean(symbol) {
        vec![format!("{symbol}.KS"), format!("{symbol}.KQ")]
    } else if us_ticker(symbol) {
        vec![symbol.replace('.', "-")]
    } else {
        vec![]
    };
    for name in names {
        let Ok(j) = request(&format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=1mo", enc(&name))).await else { continue };
        let r = chart_result(&j);
        let empty = vec![];
        let t = r.and_then(|r| get(r, "timestamp")).and_then(|v| v.as_array()).unwrap_or(&empty);
        let c = r.and_then(|r| get(r, "indicators")).and_then(|i| get(i, "quote")).and_then(|q| q.as_array()).and_then(|a| a.first()).and_then(|q| get(q, "close")).and_then(|v| v.as_array()).unwrap_or(&empty);
        let offset = Some(f(r.and_then(|r| get(r, "meta")).and_then(|m| get(m, "gmtoffset")))).filter(|x| !x.is_nan() && *x != 0.0).unwrap_or(0.0);
        if t.is_empty() {
            continue;
        }
        for i in (0..t.len()).rev() {
            let d = bar_day(t.get(i), offset)?;
            if d.as_str() >= day {
                continue;
            }
            // the session right before is the only answer: an empty close there is never replaced by an older day's close
            let Some(close) = finite(c.get(i)).filter(|x| *x > 0.0) else { break };
            if parse_date(day) - parse_date(&d) > 8.0 * 864e5 {
                break;
            }
            return Ok(Some(json!({"close": jsjson::num(close), "closeDay": d, "source": "yahoo", "name": name})));
        }
    }
    Ok(None)
}

fn naver_after_hours(j: &Value) -> bool {
    let kind = or_empty(get(j, "marketSessionType")).to_lowercase();
    if kind.contains("after") || kind.contains("over") || kind.contains("pre") {
        return true;
    }
    let hm = jsjson::slice_utf16(&or_empty(get(j, "localTradedAt")), 16);
    let tail: Vec<u16> = hm.encode_utf16().skip(11).collect();
    tail > "15:30".encode_utf16().collect::<Vec<u16>>()
}

/// KRX close of the day from Yahoo regularMarketPrice (Naver's after-hours closePrice is the unified last price)
async fn yahoo_krx_close(symbol: &str, day: &str) -> Result<Option<(f64, String)>, JsErr> {
    for name in [format!("{symbol}.KS"), format!("{symbol}.KQ")] {
        let Ok(j) = request(&format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=5d", enc(&name))).await else { continue };
        let m = chart_result(&j).and_then(|r| get(r, "meta"));
        let price = f(m.and_then(|m| get(m, "regularMarketPrice")));
        let at = f(m.and_then(|m| get(m, "regularMarketTime")));
        let offset = Some(f(m.and_then(|m| get(m, "gmtoffset")))).filter(|x| !x.is_nan() && *x != 0.0).unwrap_or(0.0);
        if price > 0.0 && at > 0.0 && day_of((at + offset) * 1000.0)? == day {
            return Ok(Some((price, iso(at * 1000.0)?)));
        }
    }
    Ok(None)
}

/// The last regular session (price, its day and the close before it), for the watch list outside regular hours.
pub async fn last_session(symbol: &str) -> Option<Value> {
    if let Some((at, v)) = session_cache().lock().unwrap().get(symbol) {
        if now_ms() - at < SESSION_FOR {
            return v;
        }
    }
    let mut value: Option<Value> = None;
    let _ = async {
        if korean(symbol) {
            let j = request(&format!("https://m.stock.naver.com/api/stock/{}/basic", enc(symbol))).await?;
            let price = number(get(&j, "closePrice"));
            let change = number(get(&j, "compareToPreviousClosePrice"));
            let day = jsjson::slice_utf16(&or_empty(get(&j, "localTradedAt")), 10);
            if price > 0.0 && change.is_finite() && price - change > 0.0 && !day.is_empty() {
                value = Some(json!({"price": jsjson::num(price), "previousClose": jsjson::num(price - change), "day": day, "time": get(&j, "localTradedAt").cloned(), "source": "naver"}));
            }
            // 3.3.7: after the close (Nextrade after-hours) Naver closePrice is the unified last price, so the KRX close comes from Yahoo
            if value.is_some() && naver_after_hours(&j) {
                if let Some((p, time)) = yahoo_krx_close(symbol, &day).await? {
                    let mut o = value.take().unwrap();
                    let m = o.as_object_mut().unwrap();
                    m.insert("price".into(), jsjson::num(p));
                    m.insert("time".into(), json!(time));
                    m.insert("source".into(), json!("naver+yahoo"));
                    value = Some(o);
                }
            }
        } else if us_ticker(symbol) {
            let j = request(&format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=1mo", enc(&symbol.replace('.', "-")))).await?;
            let m = chart_result(&j).and_then(|r| get(r, "meta"));
            let offset = Some(f(m.and_then(|m| get(m, "gmtoffset")))).filter(|x| !x.is_nan() && *x != 0.0).unwrap_or(0.0);
            let price = f(m.and_then(|m| get(m, "regularMarketPrice")));
            let at = f(m.and_then(|m| get(m, "regularMarketTime")));
            if price > 0.0 && at > 0.0 {
                let day = day_of((at + offset) * 1000.0)?;
                let base = from_yahoo(symbol, &day).await?;
                if let Some(close) = base.as_ref().and_then(|b| b.get("close")).and_then(|c| c.as_f64()).filter(|c| *c > 0.0) {
                    value = Some(json!({"price": jsjson::num(price), "previousClose": jsjson::num(close), "day": day, "time": iso(at * 1000.0)?, "source": "yahoo"}));
                }
            }
        }
        Ok::<(), JsErr>(())
    }
    .await;
    session_cache().lock().unwrap().set(symbol, (now_ms(), value.clone()));
    value
}

async fn lookup(symbol: &str, day: &str) -> Result<Option<Value>, JsErr> {
    if korean(symbol) {
        if let Some(v) = from_naver(symbol, day).await {
            return Ok(Some(v));
        }
    }
    from_yahoo(symbol, day).await
}

async fn one(symbol: &str, day: &str) -> Result<Option<Value>, JsErr> {
    let key = format!("{symbol}|{day}");
    if let Some((at, v)) = cache().lock().unwrap().get(&key) {
        if now_ms() - at < if v.is_some() { OK_FOR } else { MISS_FOR } {
            return Ok(v);
        }
    }
    let (s, d, k) = (symbol.to_string(), day.to_string(), key.clone());
    flight()
        .run(&key, async move {
            let v = lookup(&s, &d).await?;
            cache().lock().unwrap().set(&k, (now_ms(), v.clone()));
            Ok(v)
        })
        .await
}

/// run `job(index)` for 0..n on PARALLEL workers; results in completion order (like the JS workers pushing to `out`)
async fn pool<F, Fut>(n: usize, job: F) -> Result<Vec<Value>, JsErr>
where
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Option<Value>, JsErr>> + Send + 'static,
{
    let job = Arc::new(job);
    let next = Arc::new(AtomicUsize::new(0));
    let out: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let err: Arc<Mutex<Option<JsErr>>> = Arc::new(Mutex::new(None));
    let mut hs = vec![];
    for _ in 0..PARALLEL {
        let (job, next, out, err) = (job.clone(), next.clone(), out.clone(), err.clone());
        hs.push(tokio::spawn(async move {
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= n {
                    break;
                }
                match job(i).await {
                    Ok(Some(v)) => out.lock().unwrap().push(v),
                    Ok(None) => {}
                    Err(e) => {
                        err.lock().unwrap().get_or_insert(e);
                        break;
                    }
                }
            }
        }));
    }
    for h in hs {
        let _ = h.await;
    }
    if let Some(e) = err.lock().unwrap().take() {
        return Err(e);
    }
    let v = std::mem::take(&mut *out.lock().unwrap());
    Ok(v)
}

/// quotes:lastSession handler body: payload {items:[symbol]} -> [{symbol, ...session}]
pub async fn quotes_last_session(p: &Value) -> Result<Value, JsErr> {
    let items: Vec<String> = get(p, "items").and_then(|i| i.as_array()).map(|a| a.iter().filter_map(|s| s.as_str()).map(|s| s.to_uppercase()).take(100).collect()).unwrap_or_default();
    let items = Arc::new(items);
    let it = items.clone();
    let out = pool(items.len(), move |i| {
        let s = it[i].clone();
        async move {
            Ok(last_session(&s).await.map(|v| {
                let mut o = Map::new();
                o.insert("symbol".into(), json!(s));
                if let Value::Object(m) = v {
                    for (k, x) in m {
                        o.insert(k, x);
                    }
                }
                Value::Object(o)
            }))
        }
    })
    .await?;
    Ok(Value::Array(out))
}

/// `^\d{4}-\d{2}-\d{2}$` on String(day)
fn day_shape(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10 && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() })
}

/// quotes:previousClose handler body: payload {items:[{symbol, day}]} -> [{symbol, day, korean, ...baseline}]
pub async fn quotes_previous_close(p: &Value) -> Result<Value, JsErr> {
    let items: Vec<(String, Value)> = get(p, "items")
        .and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|i| {
                    let sym = get(i, "symbol")?.as_str()?.to_string();
                    let day = get(i, "day")?;
                    day_shape(&jsjson::to_js_string(day)).then(|| (sym, day.clone()))
                })
                .take(100)
                .collect()
        })
        .unwrap_or_default();
    let items = Arc::new(items);
    let it = items.clone();
    let out = pool(items.len(), move |i| {
        let (sym, day) = it[i].clone();
        async move {
            let up = sym.to_uppercase();
            let base = one(&up, &jsjson::to_js_string(&day)).await?;
            let mut o = Map::new();
            o.insert("symbol".into(), json!(sym));
            o.insert("day".into(), day);
            o.insert("korean".into(), json!(korean(&up)));
            if let Some(Value::Object(m)) = base {
                for (k, x) in m {
                    o.insert(k, x);
                }
            }
            Ok(Some(Value::Object(o)))
        }
    })
    .await?;
    Ok(Value::Array(out))
}

pub fn text(v: &Value) -> String {
    util::stringify(v)
}
