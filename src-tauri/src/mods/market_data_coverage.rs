//! Port of `market-data/coverage.cjs` (market data engine, stage 2): what each daily series already holds, and requests
//! for only what it lacks, from the symbol's reference source. State: `<userData>/market-data/coverage-v1.json`
//! `{version, series: {'source|SYMBOL|1d': record}}` (same JSON text as the JS: key order, JS number format).
//!
//! API: `Coverage::new(engine, file)` (via `Engine::coverage()`), `set_fetcher(name, Fetcher)`, `fetcher(name)`,
//! `set_us_source(Fn(&str) -> Option<String>)`, `source_of(symbol)`, `key(..)`, `record(source, symbol)`,
//! `last_session(market)`, `calendar(market, from, to)`, `stored_days(..)`, `plan(&req)`, `ensure(req, opts, again)`,
//! `ranges_of(..)`, `snapshot(symbol)`, `log()`, `save()`.
//! Fetchers (`Fetcher` = `Fn(symbol, opts, cancelled) -> BoxFut<Result<Value, ApiErr>>`): 'yahoo'/'alpaca' get
//! `(symbol, {period1, period2} | {})` -> candles array; 'toss' gets `(symbol, {symbol, interval:'1d', count:200, before})`
//! (the JS passed only that object) -> `{candles, nextBefore}`. Fetcher errors come back unchanged (status etc. kept).
//! `ensure(req, Option<hub_common::EnsureOpts>, again) -> Result<Value, ApiErr>`; `on_page(rows)`.
//! Differences: none known. Clock = `Date.now()` (`PENNY_FIXED_NOW_MS` in tests), as the JS `now` option.
use super::history_store::{date_parse, now_ms, num};
use super::hub_common::BoxFut;
use super::market_common::truthy;
use super::market_data::{candle_day, day_key, md_port, upper, Engine};
use super::ui_common::js_stringify;
use crate::jsutil::js_string;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use penny_core::history_store::util::{iso, parse_date};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock, Weak};

pub use super::hub_common::{ApiErr, EnsureOpts};
pub type Cancelled = Arc<dyn Fn() -> bool + Send + Sync>;
/// `(symbol, opts, cancelled) -> result` (see the module doc for the argument shapes).
pub type Fetcher = Arc<dyn Fn(String, Value, Cancelled) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;

const TAIL_RETRY: f64 = 3_600_000.0;
pub const FULL_FROM: &str = "1950-01-01";
const OLD_GAP_WEEKDAYS: usize = 8;
const DAY: f64 = 86_400_000.0;
const EMPTY_TTL: f64 = 7.0 * DAY;
const OLD_EMPTY_TTL: f64 = 365.0 * DAY;
const MAX_TOSS_PAGES: usize = 200;
const TAIL_OVERLAP: i64 = 21;
pub fn references(market: &str) -> &'static [&'static str] {
    if market == "KR" {
        &["KOSPI", "KOSDAQ", "005930"]
    } else {
        &["SPY", "QQQ", "IWM"]
    }
}

fn ymd(day: &str) -> Option<(i64, i64, i64)> {
    let b = day.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    Some((day[0..4].parse().ok()?, day[5..7].parse().ok()?, day[8..10].parse().ok()?))
}
/// `addDays(day, n)` (Err = the RangeError of an invalid date)
pub fn add_days(day: &str, n: i64) -> Result<String, String> {
    let ms = parse_date(&format!("{day}T12:00:00Z"));
    if !ms.is_finite() || ymd(day).is_none() {
        return Err("Invalid time value".into());
    }
    Ok(iso(ms + n as f64 * DAY)[..10].to_string())
}
pub fn weekday(day: &str) -> bool {
    let ms = parse_date(&format!("{day}T12:00:00Z"));
    if !ms.is_finite() {
        return true;
    }
    let dow = ((ms / DAY).floor() as i64 + 4).rem_euclid(7);
    dow != 0 && dow != 6
}
fn day_start_sec(day: &str) -> f64 {
    (parse_date(&format!("{day}T00:00:00Z")) / 1000.0).floor()
}
/// Group the missing days into runs that are consecutive on the trading calendar.
pub fn runs_of(missing: &[String], calendar: &[String]) -> Vec<(String, String)> {
    let at: HashMap<&String, usize> = calendar.iter().enumerate().map(|(i, d)| (d, i)).collect();
    let mut out: Vec<(String, String)> = vec![];
    for d in missing {
        if let Some(last) = out.last_mut() {
            if let (Some(a), Some(b)) = (at.get(d), at.get(&last.1)) {
                if *a == b + 1 {
                    last.1 = d.clone();
                    continue;
                }
            }
        }
        out.push((d.clone(), d.clone()));
    }
    out
}
/// coverage.cjs `recentSteps`: days since `since` that opened 31 % lower or 45 % higher than the previous close. A split the
/// store once missed looks like that; such a series is fetched whole once, a real jump is remembered in `steps`.
const STEP_DAYS: i64 = 180;
fn recent_steps(r: &Value, market: &str, since: &str) -> Vec<String> {
    let n = super::history_store::js_number;
    let rows = r["candles"].as_array().map(|a| a.as_slice()).unwrap_or_default();
    rows.windows(2)
        .filter_map(|w| {
            let q = n(w[1].get("openPrice")) / n(w[0].get("closePrice"));
            if !(q.is_finite() && q > 0.0 && (q < 0.69 || q > 1.45)) {
                return None;
            }
            candle_day(&w[1]["timestamp"], date_parse(w[1].get("timestamp")), market).ok().filter(|d| d.as_str() >= since)
        })
        .collect()
}
fn pair(r: &(String, String)) -> Value {
    json!([r.0, r.1])
}

struct Cal {
    at: f64,
    days: HashSet<String>,
    first: String,
    last: String,
    empty: bool,
}

type SharedRes = Shared<BoxFuture<'static, Result<Value, ApiErr>>>;

pub struct Coverage {
    engine: Weak<Engine>,
    pub file: PathBuf,
    fetchers: RwLock<HashMap<String, Fetcher>>,
    us_source: RwLock<Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>>,
    log: Mutex<Vec<Value>>,
    calendars: Mutex<HashMap<String, Cal>>,
    state: Mutex<Value>,
    running: Mutex<HashMap<String, SharedRes>>,
    gate: super::hub_common::SaveGate,
}

impl Coverage {
    pub fn new(engine: Weak<Engine>, file: PathBuf) -> Arc<Coverage> {
        let mut state = json!({"version": 1, "series": {}});
        if let Some(s) = super::market_common::read_json(&file) {
            if s.get("version") == Some(&json!(1)) && s.get("series").is_some_and(truthy) {
                state = s;
            }
        }
        Arc::new(Coverage { engine, file, fetchers: RwLock::new(HashMap::new()), us_source: RwLock::new(None), log: Mutex::new(vec![]), calendars: Mutex::new(HashMap::new()), state: Mutex::new(state), running: Mutex::new(HashMap::new()), gate: super::hub_common::SaveGate::new(std::time::Duration::from_secs(10)) })
    }
    fn engine(&self) -> Arc<Engine> {
        self.engine.upgrade().expect("market data engine")
    }
    fn now(&self) -> f64 {
        now_ms()
    }
    /// After each symbol: the file holds all of them, so it is written at most every 10 s (and at quit: `flush`).
    fn save_soon(self: &Arc<Self>) -> Result<(), String> {
        match self.gate.later() {
            None => self.save(),
            Some(None) => Ok(()),
            Some(Some(d)) => {
                let me = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(d).await;
                    me.gate.fired();
                    if let Err(e) = me.save() {
                        crate::host::log(&format!("coverage: {e}"));
                    }
                });
                Ok(())
            }
        }
    }
    pub fn flush(&self) {
        if self.gate.pending() {
            let _ = self.save();
        }
    }
    pub fn save(&self) -> Result<(), String> {
        self.gate.wrote();
        let text = js_stringify(&self.state.lock().unwrap());
        if let Some(d) = self.file.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        super::market_common::write_replace(&self.file, text.as_bytes())
    }
    /// name: 'yahoo' | 'alpaca' | 'toss'
    pub fn set_fetcher(&self, name: &str, f: Fetcher) {
        self.fetchers.write().unwrap().insert(name.to_string(), f);
    }
    /// `coverage.fetchers[name]`
    pub fn fetcher(&self, name: &str) -> Option<Fetcher> {
        self.fetchers.read().unwrap().get(name).cloned()
    }
    /// `coverage.usSource = symbol => 'alpaca'|'toss'|'yahoo'` (toss-backend's credential route)
    pub fn set_us_source(&self, f: Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>) {
        *self.us_source.write().unwrap() = f;
    }
    pub fn source_of(&self, symbol: &str) -> String {
        let s = symbol.to_uppercase();
        if super::market_data::is_kr_index(&s) {
            return "yahoo".into();
        }
        if super::market_data::market_of(&s) == "US" {
            let f = self.us_source.read().unwrap().clone();
            return f.and_then(|f| f(&s)).filter(|x| !x.is_empty()).unwrap_or_else(|| "yahoo".into());
        }
        "toss".into()
    }
    fn store_of(&self, source: &str) -> Arc<super::history_store::Store> {
        let e = self.engine();
        match source {
            "alpaca" => e.stores.alpaca(),
            "yahoo" => e.stores.yahoo(),
            _ => e.stores.main(),
        }
    }
    pub fn key(&self, source: &str, symbol: &str, interval: &str) -> String {
        format!("{}|{}|{}", source, symbol.to_uppercase(), interval)
    }
    pub fn record(&self, source: &str, symbol: &str) -> Option<Value> {
        self.state.lock().unwrap()["series"].get(self.key(source, symbol, "1d")).cloned()
    }
    pub fn last_session(&self, market: &str) -> String {
        md_port::last_session(market, self.now()).unwrap_or_default()
    }
    fn with_rec<T>(&self, key: &str, f: impl FnOnce(&mut Map<String, Value>) -> T) -> T {
        let mut st = self.state.lock().unwrap();
        let series = st["series"].as_object_mut().expect("series");
        let rec = series.get_mut(key).and_then(|r| r.as_object_mut()).expect("record");
        f(rec)
    }

    /// Trading days of a market in [from, to]: reference days inside the span they cover, weekdays elsewhere.
    pub async fn calendar(&self, market: &str, from: &str, to: &str) -> Result<Vec<String>, String> {
        let fresh = self.calendars.lock().unwrap().get(market).is_some_and(|c| self.now() - c.at <= 600000.0);
        if !fresh {
            let mut days = HashSet::new();
            for s in references(market) {
                if let Ok(r) = self.engine().merged_series(s, None, false).await {
                    let mut got = vec![];
                    let mut ok = true;
                    for x in &r.candles {
                        match candle_day(&x["timestamp"], date_parse(x.get("timestamp")), market) {
                            Ok(d) => got.push(d),
                            Err(_) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    // a throw inside the JS loop keeps the days added before it
                    days.extend(got);
                    let _ = ok;
                }
            }
            let mut list: Vec<&String> = days.iter().collect();
            list.sort();
            let (first, last) = (list.first().map(|s| s.to_string()).unwrap_or_else(|| "9999-99-99".into()), list.last().map(|s| s.to_string()).unwrap_or_else(|| "0000-00-00".into()));
            let empty = list.is_empty();
            self.calendars.lock().unwrap().insert(market.to_string(), Cal { at: self.now(), days, first, last, empty });
        }
        let cals = self.calendars.lock().unwrap();
        let c = &cals[market];
        let mut out = vec![];
        let mut d = from.to_string();
        while d.as_str() <= to {
            let inside = d >= c.first && d <= c.last;
            if if inside { c.days.contains(&d) } else { weekday(&d) } {
                out.push(d.clone());
            }
            d = add_days(&d, 1)?;
        }
        Ok(out)
    }
    async fn stored_candles(&self, source: &str, symbol: &str) -> Value {
        self.store_of(source).read(&json!({"symbol": symbol, "interval": "1d", "adjusted": true, "limit": 50000})).await.unwrap_or_else(|_| json!({"candles": []}))
    }
    pub async fn stored_days(&self, source: &str, symbol: &str, market: &str) -> Vec<String> {
        Self::days_of(&self.stored_candles(source, symbol).await, market)
    }
    fn days_of(r: &Value, market: &str) -> Vec<String> {
        let mut set: Vec<String> = r["candles"].as_array().map(|a| a.iter().filter_map(|c| candle_day(&c["timestamp"], date_parse(c.get("timestamp")), market).ok()).collect()).unwrap_or_default();
        set.sort();
        set.dedup();
        set
    }

    /// What ensure() would request: missing runs inside the series, an older head and the newest tail.
    pub async fn plan(&self, req: &Value) -> Result<Value, String> {
        let symbol = upper(req.get("symbol"));
        let interval = req.get("interval").cloned().unwrap_or(json!("1d"));
        if interval != "1d" {
            return Err("coverage: only daily series (stage 2)".into());
        }
        let range = req.get("range").cloned().unwrap_or(json!({}));
        let rs = |k: &str| range.get(k).filter(|v| truthy(v)).map(js_string);
        let market = super::market_data::market_of(&symbol);
        let source = self.source_of(&symbol);
        let rec = self.record(&source, &symbol).unwrap_or(json!({}));
        let stored = self.stored_candles(&source, &symbol).await;
        let have = Self::days_of(&stored, market);
        let ls = self.last_session(market);
        let step_since = add_days(&ls, -STEP_DAYS)?;
        let to = match rs("to") {
            Some(t) if t < ls => t,
            _ => ls,
        };
        if have.is_empty() {
            return Ok(json!({"symbol": symbol, "market": market, "source": source, "have": 0, "to": to, "full": true, "runs": [], "tail": null, "head": null}));
        }
        let (first, last) = (have[0].clone(), have[have.len() - 1].clone());
        let set: HashSet<&String> = have.iter().collect();
        let from = match rs("from") {
            Some(f) if f > first => f,
            _ => first.clone(),
        };
        let inside = self.calendar(market, &from, if last < to { &last } else { &to }).await?;
        let now = self.now();
        let ref_first = || {
            let c = self.calendars.lock().unwrap();
            match c.get(market) {
                Some(c) if !c.empty => c.first.clone(),
                _ => "0000-00-00".to_string(),
            }
        };
        let empties: Vec<Value> = rec.get("empty").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let fresh = |r: &(String, String)| {
            let rf = ref_first();
            empties.iter().any(|e| {
                let (a, b) = (e[0].as_str().unwrap_or(""), e[1].as_str().unwrap_or(""));
                let t = super::history_store::js_number(e.get(2));
                e[0].is_string() && e[1].is_string() && a <= r.0.as_str() && b >= r.1.as_str() && now - t < if r.1 < rf { OLD_EMPTY_TTL } else { EMPTY_TTL }
            })
        };
        let at: HashMap<&String, usize> = inside.iter().enumerate().map(|(i, d)| (d, i)).collect();
        let missing: Vec<String> = inside.iter().filter(|d| !set.contains(d)).cloned().collect();
        let rf = ref_first();
        let runs: Vec<(String, String)> = runs_of(&missing, &inside).into_iter().filter(|r| !fresh(r) && (r.1 >= rf || at[&r.1] - at[&r.0] + 1 >= OLD_GAP_WEEKDAYS)).collect();
        let tail_days = if last < to { self.calendar(market, &add_days(&last, 1)?, &to).await? } else { vec![] };
        let te = rec.get("tailEmpty");
        let te_fresh = te.is_some_and(|t| t.get("to") == Some(&json!(to)) && now - { let a = super::history_store::js_number(t.get("at")); if a.is_nan() || a == 0.0 { 0.0 } else { a } } < TAIL_RETRY);
        let tail = if !tail_days.is_empty() && !te_fresh { json!([tail_days[0], tail_days[tail_days.len() - 1]]) } else { Value::Null };
        let needs_full = rec.get("needsFull").is_some_and(truthy);
        let head_from = if needs_full { Some(FULL_FROM.to_string()) } else { rs("from") };
        let listed_ok = rec.get("listedFrom").filter(|v| truthy(v)).is_some_and(|l| js_string(l) <= first);
        let head_days = match &head_from {
            Some(h) if *h < first && (needs_full || !listed_ok) => self.calendar(market, h, &add_days(&first, -1)?).await?,
            _ => vec![],
        };
        let head = if !head_days.is_empty() && !fresh(&(head_days[0].clone(), head_days[head_days.len() - 1].clone())) { json!([head_days[0], head_days[head_days.len() - 1]]) } else { Value::Null };
        let known = rec.get("steps").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let steps: Vec<String> = recent_steps(&stored, market, &step_since).into_iter().filter(|d| !known.iter().any(|k| k == d.as_str())).collect();
        let mut plan = json!({"symbol": symbol, "market": market, "source": source, "have": have.len(), "first": first, "last": last, "to": to, "full": false, "runs": runs.iter().map(pair).collect::<Vec<_>>(), "tail": tail, "head": head});
        if !steps.is_empty() {
            plan["steps"] = json!(steps);
        }
        Ok(plan)
    }

    /// Fetch only the planned ranges from the reference source and write them to its store. One pass per series at a
    /// time: a second caller waits for the running one (`again` = the post-reset pass, never shared).
    pub fn ensure(self: &Arc<Self>, req: Value, opts: Option<EnsureOpts>, again: bool) -> BoxFuture<'static, Result<Value, ApiErr>> {
        let me = self.clone();
        let opts = opts.unwrap_or_else(|| EnsureOpts { cancelled: Arc::new(|| false), on_page: None, on_request: None });
        if again {
            return async move { me.ensure_once(req, opts, true).await }.boxed();
        }
        let sym = upper(req.get("symbol"));
        let id = self.key(&self.source_of(&sym), &sym, "1d");
        let mut running = self.running.lock().unwrap();
        if let Some(live) = running.get(&id) {
            return live.clone().boxed();
        }
        let me2 = me.clone();
        let id2 = id.clone();
        let h = tauri::async_runtime::spawn(async move { me2.ensure_once(req, opts, false).await });
        let work: SharedRes = async move { h.await.unwrap_or_else(|e| Err(ApiErr::new(e.to_string()))) }.boxed().shared();
        running.insert(id.clone(), work.clone());
        drop(running);
        async move {
            let r = work.clone().await;
            let mut running = me.running.lock().unwrap();
            if running.get(&id2).is_some_and(|w| w.ptr_eq(&work)) {
                running.remove(&id2);
            }
            r
        }
        .boxed()
    }

    fn ensure_once(self: Arc<Self>, req: Value, opts: EnsureOpts, again: bool) -> BoxFuture<'static, Result<Value, ApiErr>> {
        async move {
            let cancelled = || (opts.cancelled)();
            let plan = self.plan(&req).await?;
            let symbol = plan["symbol"].as_str().unwrap_or("").to_string();
            let source = plan["source"].as_str().unwrap_or("").to_string();
            let market = plan["market"].as_str().unwrap_or("US").to_string();
            let fetch = self.fetcher(&source).ok_or_else(|| format!("coverage: no fetcher for {source}"))?;
            let store = self.store_of(&source);
            let key = self.key(&source, &symbol, "1d");
            {
                let mut st = self.state.lock().unwrap();
                let series = st["series"].as_object_mut().expect("series");
                let exists = series.get(&key).is_some_and(truthy);
                if !exists {
                    series.insert(key.clone(), json!({"source": source, "symbol": symbol, "interval": "1d"}));
                }
            }
            let mut requests: Vec<Value> = vec![];
            let mut reset = false;
            let cancel_cb: Cancelled = opts.cancelled.clone();
            let ask = |symbol: String, args: Value| {
                self.with_rec(&key, |rec| {
                    let n = super::history_store::js_number(rec.get("requests"));
                    rec.insert("requests".into(), num(if n.is_nan() || n == 0.0 { 1.0 } else { n + 1.0 }));
                });
                if let Some(f) = &opts.on_request {
                    f();
                }
                fetch(symbol, args, cancel_cb.clone())
            };
            let on_page = |rows: usize| {
                if let Some(f) = &opts.on_page {
                    f(rows as f64);
                }
            };
            let body = async {
                let mut wanted: Vec<(Option<String>, String, &str)> = vec![];
                if plan["full"] == true {
                    let to = plan.get("to").filter(|v| truthy(v)).map(js_string).unwrap_or_else(|| self.last_session(&market));
                    wanted.push((None, to, "full"));
                }
                if let Some(h) = plan["head"].as_array() {
                    wanted.push((Some(js_string(&h[0])), js_string(&h[1]), "head"));
                }
                for r in plan["runs"].as_array().cloned().unwrap_or_default() {
                    wanted.push((Some(js_string(&r[0])), js_string(&r[1]), "gap"));
                }
                if let Some(t) = plan["tail"].as_array() {
                    wanted.push((Some(add_days(plan["last"].as_str().unwrap_or(""), -TAIL_OVERLAP)?), js_string(&t[1]), "tail"));
                }
                if plan.get("steps").is_some() {
                    wanted = vec![(None, self.last_session(&market), "full")]; // covers the other ranges too
                }
                for (from, to, kind) in wanted {
                    if cancelled() {
                        break;
                    }
                    let mut candles: Vec<Value> = vec![];
                    let mut exhausted = source != "toss";
                    let mut reached = false;
                    if source != "toss" {
                        let range = match &from {
                            Some(f) => json!({"period1": num(day_start_sec(&add_days(f, -1)?)), "period2": num(day_start_sec(&add_days(&to, 2)?))}),
                            None => json!({}),
                        };
                        let r = ask(symbol.clone(), range).await?;
                        candles = r.as_array().cloned().unwrap_or_default();
                        on_page(candles.len());
                    } else {
                        let mut before = json!(iso(parse_date(&format!("{}T00:00:00+09:00", add_days(&to, 1)?))));
                        for _ in 0..MAX_TOSS_PAGES {
                            if cancelled() {
                                break;
                            }
                            let r = ask(symbol.clone(), json!({"symbol": symbol, "interval": "1d", "count": 200, "before": before})).await?;
                            let rows: Vec<Value> = r.get("candles").filter(|v| truthy(v)).and_then(|v| v.as_array()).cloned().unwrap_or_default();
                            candles.extend(rows.iter().cloned());
                            on_page(rows.len());
                            let oldest = rows.iter().fold(f64::INFINITY, |a, c| {
                                let t = date_parse(c.get("timestamp"));
                                if a.is_nan() || t.is_nan() {
                                    f64::NAN
                                } else {
                                    a.min(t)
                                }
                            });
                            let next = r.get("nextBefore").cloned().unwrap_or(Value::Null);
                            if rows.is_empty() || !truthy(&next) {
                                exhausted = true;
                                break;
                            }
                            if let Some(f) = &from {
                                if day_key(oldest, &market)? <= *f {
                                    reached = true;
                                    break;
                                }
                            }
                            let np = date_parse(Some(&next));
                            if !np.is_finite() || np >= date_parse(Some(&before)) {
                                break;
                            }
                            // A cursor that jumps far past the oldest bar returned would skip a range: step from the bar.
                            before = if np < oldest - 10.0 * DAY { json!(iso(oldest)) } else { next };
                        }
                    }
                    if cancelled() {
                        break;
                    }
                    let lower = match &from {
                        Some(f) => Some(add_days(f, if kind == "tail" { 0 } else { -3 })?),
                        None => None,
                    };
                    let mut keep = vec![];
                    let mut days: HashSet<String> = HashSet::new();
                    for c in &candles {
                        let d = candle_day(&c["timestamp"], date_parse(c.get("timestamp")), &market)?;
                        if d <= to && lower.as_ref().is_none_or(|l| d >= *l) {
                            keep.push(c.clone());
                            days.insert(d);
                        }
                    }
                    let note = json!({"at": num(self.now()), "symbol": symbol, "source": source, "from": from, "to": to, "got": keep.len()});
                    requests.push(note.clone());
                    {
                        let mut log = self.log.lock().unwrap();
                        log.push(note);
                        if log.len() > 500 {
                            let n = log.len() - 500;
                            log.drain(0..n);
                        }
                    }
                    if !keep.is_empty() {
                        let m = store.merge(&json!({"symbol": symbol, "interval": "1d", "adjusted": true}), &json!({"candles": keep})).await?;
                        if m.get("reset").is_some_and(truthy) {
                            reset = true;
                            self.with_rec(&key, |rec| {
                                rec.insert("needsFull".into(), json!(true));
                                rec.shift_remove("listedFrom");
                            });
                            self.save()?;
                        }
                    }
                    let mut sorted: Vec<&String> = days.iter().collect();
                    sorted.sort();
                    if let Some(steps) = plan.get("steps").and_then(|v| v.as_array()) {
                        self.with_rec(&key, |rec| {
                            let mut list = rec.get("steps").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                            list.extend(steps.iter().cloned());
                            let n = list.len().saturating_sub(20);
                            rec.insert("steps".into(), Value::Array(list[n..].to_vec()));
                        });
                    }
                    if kind == "full" && !keep.is_empty() && exhausted {
                        let f = sorted[0].clone();
                        self.with_rec(&key, |rec| rec.insert("listedFrom".into(), json!(f)));
                    }
                    if (kind == "full" || kind == "head") && (exhausted || reached) && !reset {
                        self.with_rec(&key, |rec| rec.shift_remove("needsFull"));
                    }
                    if kind == "tail" {
                        let newer = days.iter().any(|d| plan["last"].as_str().is_some_and(|l| d.as_str() > l));
                        let now = self.now();
                        self.with_rec(&key, |rec| {
                            if newer {
                                rec.shift_remove("tailEmpty");
                            } else {
                                rec.insert("tailEmpty".into(), json!({"to": to, "at": num(now)}));
                            }
                        });
                    }
                    if kind == "head" && exhausted {
                        let first = plan["first"].as_str().unwrap_or("").to_string();
                        if !days.iter().any(|d| *d < first) {
                            self.with_rec(&key, |rec| rec.insert("listedFrom".into(), json!(first)));
                        }
                    }
                    // A gap the source answered without any of its days: remember it for a week instead of asking every pass.
                    if kind == "gap" {
                        let f = from.clone().unwrap_or_default();
                        if !days.iter().any(|d| *d >= f && *d <= to) {
                            let now = self.now();
                            self.with_rec(&key, |rec| {
                                let mut list: Vec<Value> = rec.get("empty").filter(|v| truthy(v)).and_then(|v| v.as_array()).cloned().unwrap_or_default();
                                list.retain(|e| now - super::history_store::js_number(e.get(2)) < OLD_EMPTY_TTL);
                                list.push(json!([f, to, num(now)]));
                                let n = list.len().saturating_sub(50);
                                rec.insert("empty".into(), Value::Array(list[n..].to_vec()));
                            });
                        }
                    }
                }
                Ok::<(), ApiErr>(())
            };
            let r = body.await;
            let now = self.now();
            self.with_rec(&key, |rec| rec.insert("checkedAt".into(), num(now)));
            self.save_soon()?;
            r?;
            // A reference symbol changed: the trading calendar is rebuilt on the next plan.
            if requests.iter().any(|q| q["got"].as_u64().is_some_and(|n| n > 0)) && references(&market).contains(&symbol.as_str()) {
                self.calendars.lock().unwrap().remove(&market);
            }
            let after = self.stored_days(&source, &symbol, &market).await;
            let (af, al) = (after.first().cloned(), after.last().cloned());
            let now = self.now();
            self.with_rec(&key, |rec| {
                rec.insert("checkedAt".into(), num(now));
                rec.insert("first".into(), json!(af));
                rec.insert("last".into(), json!(al));
                rec.insert("rows".into(), json!(after.len()));
            });
            let ranges = if after.is_empty() { vec![] } else { self.ranges_of(&after, &self.calendar(&market, &after[0], &after[after.len() - 1]).await?) };
            self.with_rec(&key, |rec| rec.insert("ranges".into(), Value::Array(ranges.iter().map(pair).collect())));
            self.save_soon()?;
            // remaining: ranges still wanted after this pass. 0 = complete.
            let remaining = if cancelled() {
                Value::Null
            } else {
                let l = self.plan(&req).await?;
                let n = usize::from(l["full"] == true) + l["runs"].as_array().map_or(0, |a| a.len()) + usize::from(!l["head"].is_null()) + usize::from(!l["tail"].is_null());
                json!(n)
            };
            let have = plan["have"].as_u64().unwrap_or(0) as i64;
            let result = json!({"plan": plan, "requests": requests, "added": (after.len() as i64 - have).max(0), "reset": reset, "first": af, "last": al, "remaining": remaining});
            // A split reset wipes the stored series: fetch its whole history once more.
            if reset && !again && !cancelled() {
                let mut range = req.get("range").filter(|v| truthy(v)).and_then(|v| v.as_object()).cloned().unwrap_or_default();
                range.insert("from".into(), json!(FULL_FROM));
                let mut req2 = req.as_object().cloned().unwrap_or_default();
                req2.insert("range".into(), Value::Object(range));
                let mut r = self.clone().ensure_once(Value::Object(req2), opts.clone(), true).await?;
                let mut all = requests.clone();
                all.extend(r["requests"].as_array().cloned().unwrap_or_default());
                r["plan"] = plan;
                r["requests"] = Value::Array(all);
                r["reset"] = json!(true);
                return Ok(r);
            }
            Ok(result)
        }
        .boxed()
    }
    /// Filled ranges of a series: maximal runs of its days that are consecutive on the trading calendar.
    pub fn ranges_of(&self, days: &[String], calendar: &[String]) -> Vec<(String, String)> {
        let set: HashSet<&String> = days.iter().collect();
        let filled: Vec<String> = calendar.iter().filter(|d| set.contains(d)).cloned().collect();
        let r = runs_of(&filled, calendar);
        r[r.len().saturating_sub(200)..].to_vec()
    }
    pub fn snapshot(&self, symbol: Option<&str>) -> Vec<Value> {
        let s = symbol.map(|x| x.to_uppercase());
        let st = self.state.lock().unwrap();
        st["series"].as_object().map(|m| m.values().filter(|r| s.as_ref().is_none_or(|s| r["symbol"].as_str() == Some(s))).cloned().collect()).unwrap_or_default()
    }
    /// `coverage.log` (newest 500 requests)
    pub fn log(&self) -> Vec<Value> {
        self.log.lock().unwrap().clone()
    }
}

/// Test channel ops (`__test:hubmd:engine` ensure/plan/snapshot/log). Fake fetchers answer from `a[1].answers`
/// (`{yahoo: {...}, toss: [...]}`: Yahoo = rows of a fixture list inside [period1, period2), Toss = 200-row pages).
pub(crate) async fn test_op(e: &Arc<Engine>, op: &str, a: &Value) -> Result<Value, String> {
    let cov = e.coverage();
    match op {
        "plan" => cov.plan(&a[0]).await,
        "snapshot" => Ok(Value::Array(cov.snapshot(a[0].as_str()))),
        "log" => Ok(Value::Array(cov.log())),
        "ensure" => {
            let fx = a[1].clone();
            if let Some(src) = fx["usSource"].as_str() {
                let src = src.to_string();
                cov.set_us_source(Some(Arc::new(move |_s: &str| Some(src.clone()))));
            }
            for name in ["yahoo", "alpaca"] {
                let list: Vec<Value> = fx["daily"].as_array().cloned().unwrap_or_default();
                cov.set_fetcher(
                    name,
                    Arc::new(move |sym: String, opt: Value, _c: Cancelled| {
                        let list = list.clone();
                        Box::pin(async move {
                            let (p1, p2) = (opt.get("period1").and_then(|v| v.as_f64()).unwrap_or(f64::NEG_INFINITY), opt.get("period2").and_then(|v| v.as_f64()).unwrap_or(f64::INFINITY));
                            Ok(Value::Array(
                                list.iter()
                                    .filter(|c| c["symbol"].as_str() == Some(sym.as_str()))
                                    .filter(|c| {
                                        let t = date_parse(c.get("timestamp")) / 1000.0;
                                        t >= p1 && t < p2
                                    })
                                    .map(|c| {
                                        let mut c = c.clone();
                                        c.as_object_mut().map(|m| m.shift_remove("symbol"));
                                        c
                                    })
                                    .collect(),
                            ))
                        })
                    }),
                );
            }
            let list: Vec<Value> = fx["daily"].as_array().cloned().unwrap_or_default();
            cov.set_fetcher(
                "toss",
                Arc::new(move |_sym: String, q: Value, _c: Cancelled| {
                    let list = list.clone();
                    Box::pin(async move {
                        let q = &q;
                        let sym = js_string(&q["symbol"]);
                        let before = date_parse(q.get("before"));
                        let mut rows: Vec<Value> = list.iter().filter(|c| c["symbol"].as_str() == Some(sym.as_str()) && date_parse(c.get("timestamp")) < before).cloned().collect();
                        rows.sort_by(|x, y| date_parse(x.get("timestamp")).total_cmp(&date_parse(y.get("timestamp"))));
                        let page: Vec<Value> = rows[rows.len().saturating_sub(200)..]
                            .iter()
                            .map(|c| {
                                let mut c = c.clone();
                                c.as_object_mut().map(|m| m.shift_remove("symbol"));
                                c
                            })
                            .collect();
                        let next = if rows.len() > 200 { json!(page[0]["timestamp"]) } else { Value::Null };
                        Ok(json!({"candles": page, "nextBefore": next}))
                    })
                }),
            );
            cov.ensure(a[0].clone(), None, false).await.map_err(|e| e.message)
        }
        _ => Err(format!("unknown op {op}")),
    }
}
