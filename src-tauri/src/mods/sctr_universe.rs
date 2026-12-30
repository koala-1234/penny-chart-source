//! Port of the `sctr-universe.cjs` glue (`rust-host/proxy/sctr-universe.cjs`; wired by toss-backend.cjs with
//! cacheDir = userData and the bundled pack lists): `market:sctr`. The trend score maths is `penny_core::sctr_universe`;
//! here: the universe walk (4 at a time), the once-a-day ranking with its cache file userData/sctr-universe-v1.json,
//! the 8 s wait for a first ranking (it keeps running in the background), the IPC handler.
//! The stored daily bars come from market-data (`marketData(app).getDaily`), which is still JS:
//! STAGE10-TODO(market-data): `set_read_daily` must be given the Rust reader when market-data moves; until then no reader
//! is installed and every read fails like a throwing readDaily (the symbol's own chart bars still score, the universe is
//! empty). Contract tests install a file reader with `PENNY_TEST_DAILY_DIR` (<dir>/<SYMBOL>.json, last `limit` rows).
//! Differences: universe members are scored 4 at a time but recorded in member order (the JS records them in completion
//! order, which is member order when reads take equal time).
use super::market_common::{arg, now_ms, truthy, write_replace};
use crate::ipc::{Ctx, Router};
use penny_core::sctr_universe as core;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

const SCTR_MIN_BARS: usize = 250;
const CACHE_VERSION: i64 = 1;
const READ_LIMIT: usize = 300;
const CONCURRENCY: usize = 4;
const WAIT_MS: u64 = 8000;

/// `readDaily(symbol, {limit})`: stored daily candles (list or {candles}); Err = the read threw.
pub type ReadDaily = Arc<dyn Fn(String, usize) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> + Send + Sync>;

static READER: RwLock<Option<ReadDaily>> = RwLock::new(None);
/// Installs the stored-daily-bars reader (market-data getDaily) for the trend rank.
pub fn set_read_daily(f: ReadDaily) {
    *READER.write().unwrap() = Some(f);
}
/// The reader of contract tests: `<dir>/<SYMBOL>.json`, the last `limit` rows.
pub fn file_reader(dir: PathBuf) -> ReadDaily {
    Arc::new(move |symbol: String, limit: usize| {
        let p = dir.join(format!("{symbol}.json"));
        Box::pin(async move {
            let b = std::fs::read(&p).map_err(|e| e.to_string())?;
            let v: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
            Ok(match v {
                Value::Array(a) => Value::Array(a[a.len().saturating_sub(limit)..].to_vec()),
                x => x,
            })
        })
    })
}
fn test_reader() -> Option<ReadDaily> {
    std::env::var_os("PENNY_TEST_DAILY_DIR").filter(|s| !s.is_empty()).map(|d| file_reader(PathBuf::from(d)))
}
async fn read_daily(symbol: &str, limit: usize) -> Result<Value, String> {
    let r = READER.read().unwrap().clone().or_else(test_reader);
    match r {
        Some(f) => f(symbol.to_string(), limit).await,
        // STAGE10-TODO(market-data)
        None => Err("readDaily: market-data is not in the host yet".into()),
    }
}
pub fn candles_of(r: &Value) -> Value {
    match r {
        Value::Array(_) => r.clone(),
        _ => r.get("candles").filter(|c| c.is_array()).cloned().unwrap_or(json!([])),
    }
}

/// `new Intl.DateTimeFormat('en-CA', {timeZone, year, month:'2-digit', day:'2-digit'}).format(new Date(ms))`
pub fn day_in(ms: f64, zone: &str) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(ms as i64) else { return String::new() };
    let tz = jiff::tz::TimeZone::get(zone).unwrap_or(jiff::tz::TimeZone::UTC);
    ts.to_zoned(tz).strftime("%Y-%m-%d").to_string()
}
/// `Date.parse('YYYY-MM-DD')` (UTC midnight)
pub fn parse_day(d: &str) -> f64 {
    jiff::civil::Date::strptime("%Y-%m-%d", d).ok().and_then(|x| x.to_zoned(jiff::tz::TimeZone::UTC).ok()).map(|z| z.timestamp().as_millisecond() as f64).unwrap_or(f64::NAN)
}
fn zone_of(u: &str) -> &'static str {
    if u == "US large caps" {
        "America/New_York"
    } else {
        "Asia/Seoul"
    }
}
fn symbol_ok(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.chars().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase() || c == '.' || c == '-')
}

struct Sctr {
    packs: Value,
    file: PathBuf,
    dir: PathBuf,
    memory: Mutex<HashMap<String, Value>>,
    disk: Mutex<Option<Map<String, Value>>>,
    pending: Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<Value>>>>,
}
static SVC: OnceLock<Arc<Sctr>> = OnceLock::new();

impl Sctr {
    fn members_of(&self, universe: &str) -> Vec<String> {
        let id = match universe {
            "KOSPI" => "kospi",
            "KOSDAQ" => "kosdaq",
            _ => "sp500",
        };
        let list = self.packs.as_array().and_then(|a| a.iter().find(|p| p.get("id").and_then(|i| i.as_str()) == Some(id))).and_then(|p| p.get("symbols")).and_then(|s| s.as_array()).cloned().unwrap_or_default();
        let mut out: Vec<String> = Vec::new();
        for s in list {
            let u = crate::jsutil::js_string(&s).to_uppercase();
            if symbol_ok(&u) && !out.contains(&u) {
                out.push(u);
            }
        }
        out
    }
    fn universe_of(&self, symbol: &str) -> Option<&'static str> {
        let b = symbol.as_bytes();
        if b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()) {
            return Some(if self.members_of("KOSDAQ").iter().any(|s| s == symbol) { "KOSDAQ" } else { "KOSPI" });
        }
        let us = (1..=10).contains(&b.len()) && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || *c == b'.' || *c == b'-');
        if us && symbol != "KOSPI" && symbol != "KOSDAQ" && !symbol.starts_with("KRW-") {
            return Some("US large caps");
        }
        None
    }
    fn load_disk(&self) -> Map<String, Value> {
        let mut d = self.disk.lock().unwrap();
        if d.is_none() {
            let mut m = Map::new();
            if let Some(v) = super::market_common::read_json(&self.file) {
                if v.get("version").and_then(|x| x.as_f64()) == Some(CACHE_VERSION as f64) {
                    if let Some(Value::Object(u)) = v.get("universes").filter(|u| truthy(u)) {
                        m = u.clone();
                    }
                }
            }
            *d = Some(m);
        }
        d.clone().unwrap_or_default()
    }
    fn save_disk(&self) {
        let d = self.disk.lock().unwrap().clone().unwrap_or_default();
        let _ = std::fs::create_dir_all(&self.dir);
        let text = core::to_text(&json!({"version": CACHE_VERSION, "universes": d}));
        if let Err(e) = write_replace(&self.file, text.as_bytes()) {
            crate::host::log(&format!("sctr cache: {e}"));
        }
    }
    async fn read_raw(symbol: &str) -> Option<(Value, Value)> {
        let list = read_daily(symbol, READ_LIMIT).await.ok()?;
        let v = core::eval(&candles_of(&list));
        let score = v.get("score").filter(|s| !s.is_null())?;
        Some((score["raw"].clone(), v["last"].clone()))
    }
    async fn build(&self, universe: &str) -> Value {
        let members = self.members_of(universe);
        let mut results: Vec<Option<(Value, Value)>> = Vec::with_capacity(members.len());
        for chunk in members.chunks(CONCURRENCY) {
            let futs: Vec<_> = chunk.iter().map(|s| Self::read_raw(s)).collect();
            for f in futs {
                results.push(f.await);
                tokio::task::yield_now().await;
            }
        }
        let zone = zone_of(universe);
        let (mut raws, mut lasts) = (Map::new(), Vec::new());
        for (s, r) in members.iter().zip(results) {
            if let Some((raw, last)) = r {
                raws.insert(s.clone(), raw);
                lasts.push((s.clone(), last));
            }
        }
        let mut count: Vec<(String, usize)> = Vec::new();
        for (_, t) in &lasts {
            let d = day_in(t.as_f64().unwrap_or(0.0), zone);
            match count.iter_mut().find(|x| x.0 == d) {
                Some(x) => x.1 += 1,
                None => count.push((d, 1)),
            }
        }
        count.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        let as_of = count.first().map(|x| Value::String(x.0.clone())).filter(|v| v.as_str() != Some("")).unwrap_or(Value::Null);
        let last_day: Map<String, Value> = lasts.iter().map(|(s, t)| (s.clone(), Value::String(day_in(t.as_f64().unwrap_or(0.0), zone)))).collect();
        json!({"day": day_in(now_ms(), zone), "builtAt": now_ms() as i64, "members": members.len(), "raws": raws, "lastDay": last_day, "asOf": as_of})
    }
    /// the ranking of `universe` for today; a first build runs in the background and is shared
    fn ranking(self: &Arc<Self>, universe: &str) -> tokio::sync::watch::Receiver<Option<Value>> {
        let today = day_in(now_ms(), zone_of(universe));
        let ready = |v: Value| tokio::sync::watch::channel(Some(v)).1;
        if let Some(m) = self.memory.lock().unwrap().get(universe).filter(|m| m["day"].as_str() == Some(today.as_str())) {
            return ready(m.clone());
        }
        if let Some(saved) = self.load_disk().get(universe).filter(|s| s.get("day").and_then(|d| d.as_str()) == Some(today.as_str())) {
            self.memory.lock().unwrap().insert(universe.to_string(), saved.clone());
            return ready(saved.clone());
        }
        let mut p = self.pending.lock().unwrap();
        if let Some(rx) = p.get(universe) {
            return rx.clone();
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        p.insert(universe.to_string(), rx.clone());
        let (me, u) = (self.clone(), universe.to_string());
        tokio::spawn(async move {
            let r = me.build(&u).await;
            me.memory.lock().unwrap().insert(u.clone(), r.clone());
            me.load_disk();
            if let Some(d) = me.disk.lock().unwrap().as_mut() {
                d.insert(u.clone(), r.clone());
            }
            me.save_disk();
            let _ = tx.send(Some(r));
            me.pending.lock().unwrap().remove(&u);
        });
        rx
    }
    async fn get(self: &Arc<Self>, symbol: &Value, bars: &Value) -> Result<Value, String> {
        let symbol = if truthy(symbol) { crate::jsutil::js_string(symbol).to_uppercase() } else { String::new() };
        if !symbol_ok(&symbol) {
            return Err("trend rank: invalid symbol".into());
        }
        let Some(universe) = self.universe_of(&symbol) else { return Err("trend rank: only Korean stocks and US stocks are ranked".into()) };
        let zone = zone_of(universe);
        let mut own = json!({"n": 0, "last": null, "score": null});
        let mut source = "stored";
        if let Ok(list) = read_daily(&symbol, READ_LIMIT).await {
            own = core::eval(&candles_of(&list));
        }
        let mut mine = own["score"].clone();
        let none = Value::Array(vec![]);
        let passed = core::eval(if bars.is_null() { &none } else { bars });
        let newer = passed["n"].as_f64().is_some_and(|n| n != 0.0) && !own["last"].is_null() && passed["last"].as_f64().unwrap_or(f64::NAN) > own["last"].as_f64().unwrap_or(f64::NAN);
        if (!truthy(&mine) || newer) && truthy(&passed["score"]) {
            mine = passed["score"].clone();
            own = passed.clone();
            source = "chart";
        }
        if !truthy(&mine) {
            return Ok(json!({"score": null, "raw": null, "parts": null, "universe": universe, "peers": 0, "coverage": 0, "asOf": null, "stale": false, "source": null, "reason": format!("too few daily bars (need {SCTR_MIN_BARS})")}));
        }
        let mut rx = self.ranking(universe);
        let r = match tokio::time::timeout(std::time::Duration::from_millis(WAIT_MS), rx.wait_for(|v| v.is_some())).await {
            Ok(Ok(v)) => v.clone(),
            _ => None,
        };
        let Some(r) = r else {
            return Ok(json!({"score": null, "raw": mine["raw"], "parts": mine["parts"], "universe": universe, "peers": 0, "coverage": 0, "asOf": null, "stale": false, "source": source, "pending": true}));
        };
        let mut peer_raws = r.get("raws").and_then(|x| x.as_object()).cloned().unwrap_or_default();
        let had = peer_raws.contains_key(&symbol);
        peer_raws.insert(symbol.clone(), mine["raw"].clone());
        let list: Vec<f64> = peer_raws.values().map(|v| v.as_f64().unwrap_or(f64::NAN)).collect();
        let members = r["members"].as_f64().unwrap_or(0.0) + if !had && !self.members_of(universe).contains(&symbol) { 1.0 } else { 0.0 };
        let symbol_day = day_in(own["last"].as_f64().unwrap_or(0.0), zone);
        let as_of = r.get("asOf").cloned().unwrap_or(Value::Null);
        let stale = match as_of.as_str().filter(|s| !s.is_empty()) {
            None => true,
            Some(a) => a < symbol_day.as_str() || (parse_day(&day_in(now_ms(), zone)) - parse_day(a)) > 4.0 * 86_400_000.0,
        };
        let raw = mine["raw"].as_f64().unwrap_or(f64::NAN);
        let coverage = if members != 0.0 { penny_round(list.len() as f64 / members * 1000.0) / 1000.0 } else { 0.0 };
        Ok(json!({"score": core::percentile(raw, &list), "raw": mine["raw"], "parts": mine["parts"], "universe": universe, "peers": list.len(),
            "coverage": coverage, "asOf": as_of, "symbolAsOf": symbol_day, "stale": stale, "source": source}))
    }
}
/// `Math.round`
fn penny_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// `clean(b)` of the IPC handler: the chart's bars, last 2000, plain fields only
fn clean(b: &Value) -> Value {
    let Some(a) = b.as_array() else { return Value::Null };
    let start = a.len().saturating_sub(2000);
    let n = |v: Option<&Value>| -> Value {
        let f = super::crypto_backend::js_number(v.unwrap_or(&Value::Null));
        let f = if v.is_none() { f64::NAN } else { f };
        if f.is_finite() {
            json!(f)
        } else {
            Value::Null
        }
    };
    Value::Array(
        a[start..]
            .iter()
            .filter(|x| x.is_object() || x.is_array())
            .map(|x| {
                let mut m = Map::new();
                m.insert("time".into(), n(x.get("time")));
                m.insert("close".into(), n(x.get("close")));
                if let Some(ts) = x.get("timestamp").and_then(|t| t.as_str()) {
                    m.insert("timestamp".into(), Value::String(crate::jsutil::slice16(ts, 40)));
                }
                if let Some(c) = x.get("closePrice").filter(|c| !c.is_null()) {
                    m.insert("closePrice".into(), n(Some(c)));
                }
                Value::Object(m)
            })
            .collect(),
    )
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let packs = std::fs::read(ctx.root.join("history-packs.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(json!([]));
    let svc = SVC
        .get_or_init(|| {
            Arc::new(Sctr { packs, file: ctx.user_data.join("sctr-universe-v1.json"), dir: ctx.user_data.clone(), memory: Mutex::default(), disk: Mutex::new(None), pending: Mutex::default() })
        })
        .clone();
    r.handle("market:sctr", move |c| {
        let svc = svc.clone();
        async move {
            let p = super::market_common::or_obj(arg(&c, 0));
            let bars = clean(p.get("bars").unwrap_or(&Value::Null));
            Ok(match svc.get(p.get("symbol").unwrap_or(&Value::Null), &bars).await {
                Ok(v) => super::market_common::ok(v),
                Err(e) => json!({"ok": false, "error": {"message": e, "status": 0}}),
            })
        }
    });
}
