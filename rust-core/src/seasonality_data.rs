//! Port of seasonality-data.cjs: per calendar month, the share of years closing up and the average / median monthly return,
//! from Yahoo monthly bars (interval=1mo&range=20y); memory + one JSON per symbol in cacheDir (24 h, stale copy on a network error).
//! The pure parts (yahooCandidates, monthlyBarsFromYahoo, seasonalityStats) are exported too; the IPC glue stays in the proxy.
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[path = "mkt_util.rs"]
mod util;
#[path = "prefs_jsjson.rs"]
mod jsjson;
pub use util::JsErr;
use util::{enc, f, fetch_json, iso, ymd_dow, Flight};

const FRESH_FOR: f64 = 864e5;
const MISS_FOR: f64 = 10.0 * 60e3;

fn kr(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
fn us(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=10).contains(&b.len()) && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}
fn alnum_upper(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// The Yahoo names to try, in order, or None when the symbol is not one Yahoo can answer.
pub fn yahoo_candidates(symbol: &str) -> Option<Vec<String>> {
    let s = jsjson::trim(symbol).to_uppercase();
    if s.is_empty() {
        return None;
    }
    match s.as_str() {
        "KOSPI" => return Some(vec!["^KS11".into()]),
        "KOSDAQ" => return Some(vec!["^KQ11".into()]),
        _ => {}
    }
    if let Some(rest) = s.strip_prefix("KRW-").filter(|r| alnum_upper(r)) {
        return Some(vec![format!("{rest}-KRW")]);
    }
    if let Some(rest) = s.strip_suffix("USDT").filter(|r| alnum_upper(r)) {
        return Some(vec![format!("{rest}-USD")]);
    }
    if kr(&s) {
        return Some(vec![format!("{s}.KS"), format!("{s}.KQ")]);
    }
    if us(&s) {
        return Some(vec![s.replace('.', "-")]);
    }
    None
}

fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    jsjson::get(v, k)
}
fn first<'a>(v: Option<&'a Value>) -> Option<&'a Value> {
    v.and_then(|a| a.as_array()).and_then(|a| a.first())
}
fn strict_num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        _ => None,
    }
}
/// Number(x) || 0
fn num_or0(v: Option<&Value>) -> f64 {
    let n = f(v);
    if n.is_nan() { 0.0 } else { n }
}

/// Yahoo chart result -> [{year, month, close}] in the exchange's own calendar, one bar per month (the later one wins).
/// +6 h: gmtoffset is today's offset, so a US month-start bar stamped in summer time must not slip into the previous month.
pub fn monthly_bars_from_yahoo(res: Option<&Value>) -> Vec<(i64, i64, f64)> {
    let empty = vec![];
    let t = res.and_then(|r| get(r, "timestamp")).and_then(|v| v.as_array()).unwrap_or(&empty);
    let q = first(res.and_then(|r| get(r, "indicators")).and_then(|i| get(i, "quote")));
    let adj = first(res.and_then(|r| get(r, "indicators")).and_then(|i| get(i, "adjclose"))).and_then(|a| get(a, "adjclose")).and_then(|v| v.as_array());
    let close = q.and_then(|q| get(q, "close")).and_then(|v| v.as_array());
    let off = num_or0(res.and_then(|r| get(r, "meta")).and_then(|m| get(m, "gmtoffset")));
    let mut by: HashMap<i64, (i64, i64, f64)> = HashMap::new();
    for (i, ts) in t.iter().enumerate() {
        let a = strict_num(adj.and_then(|a| a.get(i)));
        let c = close.and_then(|c| c.get(i));
        let v = match a {
            Some(a) if a > 0.0 => Some(a),
            _ => strict_num(c),
        };
        let Some(v) = v.filter(|v| *v > 0.0) else { continue };
        let secs = f(Some(ts));
        if secs.is_nan() {
            continue;
        }
        let (year, month, ..) = ymd_dow((secs + off + 6.0 * 3600.0) * 1000.0);
        by.insert(year * 12 + month - 1, (year, month, v));
    }
    let mut keys: Vec<i64> = by.keys().copied().collect();
    keys.sort();
    keys.into_iter().map(|k| by[&k]).collect()
}

fn median(a: &[f64]) -> Option<f64> {
    if a.is_empty() {
        return None;
    }
    let mut s = a.to_vec();
    s.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let m = s.len() >> 1;
    Some(if s.len() % 2 == 1 { s[m] } else { (s[m - 1] + s[m]) / 2.0 })
}

/// list.slice(-n)
fn tail<T>(list: &[T], n: f64) -> &[T] {
    let n = if n.is_nan() { 0.0 } else { n.trunc() };
    let start = -n;
    let len = list.len() as f64;
    let from = if start < 0.0 { (len + start).max(0.0) } else { start.min(len) };
    &list[from as usize..]
}

/// monthly_bars: any order; now (ms) and utc_offset_sec decide the "current month" (never counted).
pub fn seasonality_stats(bars: &[Value], now: f64, max_years: f64, utc_offset_sec: f64) -> Value {
    let (y, m, ..) = ymd_dow(now + utc_offset_sec * 1000.0);
    let valid_now = (now + utc_offset_sec * 1000.0).is_finite();
    let current = y * 12 + m - 1;
    let mut by: HashMap<i64, f64> = HashMap::new();
    for b in bars {
        let (y, m, c) = (f(get(b, "year")), f(get(b, "month")), f(get(b, "close")));
        if y.fract() == 0.0 && y.is_finite() && m.fract() == 0.0 && (1.0..=12.0).contains(&m) && c > 0.0 {
            by.insert(y as i64 * 12 + m as i64 - 1, c);
        }
    }
    let mut keys: Vec<i64> = by.keys().copied().filter(|k| valid_now && *k < current).collect();
    keys.sort();
    let mut per: Vec<Vec<(i64, f64)>> = vec![vec![]; 12];
    for k in keys {
        let Some(prev) = by.get(&(k - 1)).copied().filter(|p| *p > 0.0) else { continue };
        per[k.rem_euclid(12) as usize].push((k.div_euclid(12), by[&k] / prev - 1.0));
    }
    let (mut first_year, mut last_year, mut years) = (None::<i64>, None::<i64>, 0usize);
    let months: Vec<Value> = per
        .iter()
        .enumerate()
        .map(|(i, list)| {
            let used = tail(list, max_years);
            let rs: Vec<f64> = used.iter().map(|x| x.1).collect();
            let up = rs.iter().filter(|r| **r > 0.0).count();
            if let (Some(a), Some(b)) = (used.first(), used.last()) {
                first_year = Some(first_year.map_or(a.0, |x| x.min(a.0)));
                last_year = Some(last_year.map_or(b.0, |x| x.max(b.0)));
                years = years.max(used.len());
            }
            let n = used.len() as f64;
            let has = !used.is_empty();
            json!({"month": i + 1, "years": used.len(), "upYears": up,
                "upPct": if has { jsjson::num(up as f64 / n * 100.0) } else { Value::Null },
                "avgReturn": if has { jsjson::num(rs.iter().fold(0.0, |a, b| a + b) / n * 100.0) } else { Value::Null },
                "medianReturn": if has { jsjson::num(median(&rs).unwrap() * 100.0) } else { Value::Null }})
        })
        .collect();
    json!({"months": months, "years": years, "firstYear": first_year, "lastYear": last_year})
}

pub struct Seasonality {
    cache_dir: Option<PathBuf>,
    memory: Mutex<HashMap<String, Value>>,
    misses: Mutex<HashMap<String, (f64, JsErr)>>,
    flight: Flight<Result<Value, JsErr>>,
}

async fn request(url: &str) -> Result<Value, JsErr> {
    fetch_json(url, &[("User-Agent", "Mozilla/5.0")], 15000).await
}

impl Seasonality {
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        Seasonality { cache_dir, memory: Mutex::new(HashMap::new()), misses: Mutex::new(HashMap::new()), flight: Flight::new() }
    }
    fn file(&self, s: &str) -> Option<PathBuf> {
        let dir = self.cache_dir.as_ref()?;
        let name: String = s.chars().map(|c| if c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.' || c == '-' || c == '^' { c } else { '_' }).collect();
        Some(dir.join(format!("seasonality-{}.json", name.replace('^', "IDX_"))))
    }
    fn read_disk(&self, s: &str) -> Option<Value> {
        let j = jsjson::read_json(&self.file(s)?)?;
        get(&j, "bars").map_or(false, |b| b.is_array()).then_some(j)
    }
    fn write_disk(&self, s: &str, entry: &Value) {
        if let (Some(file), Some(dir)) = (self.file(s), &self.cache_dir) {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(file, util::stringify(entry));
        }
    }

    async fn download(symbol: &str, candidates: &[String], now: f64) -> Result<Value, JsErr> {
        let mut last: Option<JsErr> = None;
        for name in candidates {
            let r = match request(&format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1mo&range=20y", enc(name))).await {
                Ok(r) => r,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            let res = get(&r, "chart").and_then(|c| get(c, "result")).and_then(|r| first(Some(r)));
            let bars = monthly_bars_from_yahoo(res);
            if !bars.is_empty() {
                let meta = res.and_then(|r| get(r, "meta"));
                let currency = match meta.and_then(|m| get(m, "currency")) {
                    Some(c) if jsjson::truthy(Some(c)) => c.clone(),
                    _ => json!(""),
                };
                return Ok(json!({
                    "at": jsjson::num(now), "yahoo": name, "offset": jsjson::num(num_or0(meta.and_then(|m| get(m, "gmtoffset")))), "currency": currency,
                    "bars": bars.iter().map(|b| json!({"year": b.0, "month": b.1, "close": jsjson::num(b.2)})).collect::<Vec<_>>()
                }));
            }
            let desc = get(&r, "chart").and_then(|c| get(c, "error")).and_then(|e| get(e, "description"));
            let msg = if jsjson::truthy(desc) { jsjson::to_js_string(desc.unwrap()) } else { format!("No monthly history for {symbol}") };
            last = Some(JsErr { message: msg, code: None, status: Some(404) });
        }
        Err(last.unwrap_or_else(|| JsErr::new(format!("No monthly history for {symbol}"))))
    }

    async fn entry_for(&self, symbol: &str, now: f64) -> Result<(Value, bool), JsErr> {
        let Some(candidates) = yahoo_candidates(symbol) else {
            return Err(JsErr { message: format!("Seasonality is not available for {symbol}"), code: Some("unsupported".into()), status: None });
        };
        let mut hit = self.memory.lock().unwrap().get(symbol).cloned();
        if hit.is_none() {
            hit = self.read_disk(symbol);
        }
        if let Some(h) = &hit {
            self.memory.lock().unwrap().insert(symbol.to_string(), h.clone());
            if now - f(get(h, "at")) < FRESH_FOR {
                return Ok((h.clone(), false));
            }
        }
        let miss = self.misses.lock().unwrap().get(symbol).cloned();
        if let Some((at, err)) = miss {
            if now - at < MISS_FOR {
                return match hit {
                    Some(h) => Ok((h, true)),
                    None => Err(err),
                };
            }
        }
        let sym = symbol.to_string();
        match self.flight.run(symbol, async move { Self::download(&sym, &candidates, now).await }).await {
            Ok(entry) => {
                self.memory.lock().unwrap().insert(symbol.to_string(), entry.clone());
                self.misses.lock().unwrap().remove(symbol);
                self.write_disk(symbol, &entry);
                Ok((entry, false))
            }
            Err(e) => {
                self.misses.lock().unwrap().insert(symbol.to_string(), (now, e.clone()));
                match hit {
                    Some(h) => Ok((h, true)),
                    None => Err(e),
                }
            }
        }
    }

    pub async fn get(&self, symbol: &str, now: f64) -> Result<Value, JsErr> {
        let s = jsjson::trim(symbol).to_uppercase();
        if s.is_empty() {
            return Err(JsErr::new("No symbol"));
        }
        let (entry, stale) = self.entry_for(&s, now).await?;
        let bars: Vec<Value> = get(&entry, "bars").and_then(|b| b.as_array()).cloned().unwrap_or_default();
        let off = match get(&entry, "offset") {
            None => 0.0,
            v => f(v),
        };
        let stats = seasonality_stats(&bars, now, 20.0, off);
        let mut o = Map::new();
        o.insert("symbol".into(), json!(s));
        if let Some(y) = get(&entry, "yahoo") {
            o.insert("yahoo".into(), y.clone());
        }
        if let Some(c) = get(&entry, "currency") {
            o.insert("currency".into(), c.clone());
        }
        o.insert("fetchedAt".into(), json!(iso(f(get(&entry, "at")))?));
        o.insert("stale".into(), json!(stale));
        if let Value::Object(m) = stats {
            for (k, v) in m {
                o.insert(k, v);
            }
        }
        Ok(Value::Object(o))
    }
}

pub fn text(v: &Value) -> String {
    util::stringify(v)
}
pub fn bars_value(res: Option<&Value>) -> Value {
    Value::Array(monthly_bars_from_yahoo(res).iter().map(|b| json!({"year": b.0, "month": b.1, "close": jsjson::num(b.2)})).collect())
}
