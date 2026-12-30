//! Port of the collector part of `yahoo-daily.cjs` (drop-in `rust-host/proxy/yahoo-daily.cjs`): the keyless daily sync
//! (one symbol at a time, state file `yahoo-daily.json` / `alpaca-daily.json` / `yahoo-kr-daily.json`, retries and back-off,
//! full pass once a month, gap-only passes through the market-data engine's ensure()). Calendar logic: `penny_core::yahoo_daily`.
//! The JS `this.done` promise (waitStopped) is a watch channel here. Hooks = the JS constructor callbacks.
use super::hub_common::{key_for, num, strip_undef, truthy, ApiErr, BoxFut, CandleStore, EnsureOpts};
use super::main_locale::t;
use crate::ipc::undef;
use penny_core::yahoo_daily as yd;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const FULL_VERSION: f64 = 2.0;
pub type FetchDaily = Arc<dyn Fn(String, Value, Arc<dyn Fn() -> bool + Send + Sync>) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;
pub type EnsureDaily = Arc<dyn Fn(Value, EnsureOpts) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;

/// JS `US = /^[A-Z][A-Z0-9.-]{0,19}$/`
pub fn accept_us(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 20 && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}
/// `KR_CODE = /^\d[0-9A-Z]{5}$/`
pub fn accept_kr(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}

struct Job {
    cancel: AtomicBool,
    symbols: Vec<String>,
}

pub struct YahooDaily {
    store: Arc<dyn CandleStore>,
    fetch_daily: FetchDaily,
    ensure: Option<EnsureDaily>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
    pub auto_enabled: bool,
    accept: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    file: PathBuf,
    state: Mutex<Map<String, Value>>,
    targets: Mutex<Vec<String>>,
    pass_total: Mutex<f64>,
    running: Mutex<Option<Arc<Job>>>,
    done: tokio::sync::watch::Sender<u64>,
    gate: super::hub_common::SaveGate,
}

/// The session day `done` ("YYYY-MM-DD") was over for more than a day in every market when the symbol was checked: a day that is
/// still missing then is a holiday (yd::last_session knows weekdays only), not a candle that comes later.
fn settled(done: &str, checked_at: f64) -> bool {
    checked_at.is_finite() && !done.is_empty() && yd::ny_date(checked_at - 48.0 * 3600000.0).is_ok_and(|d| d.as_str() >= done)
}

pub struct Options {
    pub dir: PathBuf,
    pub store: Arc<dyn CandleStore>,
    pub fetch_daily: FetchDaily,
    pub ensure: Option<EnsureDaily>,
    pub now: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
    pub auto_enabled: bool,
    pub state_file: String,
    pub accept: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

fn err_text(e: &impl std::fmt::Display) -> String {
    e.to_string()
}

impl YahooDaily {
    pub fn new(o: Options) -> Arc<YahooDaily> {
        let file = o.dir.join(&o.state_file);
        let mut state = json!({"version": 1, "enabled": true, "status": "idle", "rows": 0, "requests": 0, "records": {}, "errors": [], "retryAt": null}).as_object().cloned().unwrap();
        if let Some(Value::Object(old)) = std::fs::read_to_string(&file).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            if old.get("version").and_then(|v| v.as_f64()) == Some(1.0) {
                for (k, v) in &old {
                    state.insert(k.clone(), v.clone());
                }
                let rec = if truthy(old.get("records")) { old["records"].clone() } else { json!({}) };
                let errs = if truthy(old.get("errors")) { old["errors"].clone() } else { json!([]) };
                state.insert("records".into(), rec);
                state.insert("errors".into(), errs);
            }
        }
        if matches!(state.get("status").and_then(|v| v.as_str()), Some("running" | "waiting" | "stopping")) {
            state.insert("status".into(), json!("interrupted"));
        }
        let (done, _) = tokio::sync::watch::channel(0);
        Arc::new(YahooDaily { store: o.store, fetch_daily: o.fetch_daily, ensure: o.ensure, now: o.now, sleep: o.sleep, auto_enabled: o.auto_enabled, accept: o.accept, file, state: Mutex::new(state), targets: Mutex::new(vec![]), pass_total: Mutex::new(0.0), running: Mutex::new(None), done, gate: super::hub_common::SaveGate::new(std::time::Duration::from_secs(30)) })
    }
    fn now(&self) -> f64 {
        (self.now)()
    }
    pub fn enabled(&self) -> bool {
        truthy(self.state.lock().unwrap().get("enabled"))
    }
    pub fn state_value(&self) -> Value {
        Value::Object(self.state.lock().unwrap().clone())
    }
    /// After each symbol, at most every 30 s: the file holds the records of all of them. No timer is needed, a pass ends with `save`.
    fn save_soon(&self) -> Result<(), String> {
        match self.gate.later() {
            None => self.save(),
            Some(_) => {
                self.gate.fired();
                Ok(())
            }
        }
    }
    pub fn save(&self) -> Result<(), String> {
        self.gate.wrote();
        let text = serde_json::to_string(&strip_undef(&Value::Object(self.state.lock().unwrap().clone()))).map_err(|e| e.to_string())?;
        super::hub_common::write_atomic(&self.file, &text, false).map_err(|e| e.to_string())
    }
    pub fn snapshot(&self) -> Value {
        let s = self.state.lock().unwrap();
        let g = |k: &str| s.get(k).cloned().unwrap_or_else(undef);
        let or = |k: &str, d: Value| if truthy(s.get(k)) { s[k].clone() } else { d };
        let targets = self.targets.lock().unwrap().len() as f64;
        let pt = *self.pass_total.lock().unwrap();
        let errs = s.get("errors").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        let n = errs.len();
        json!({
            "enabled": g("enabled"), "autoEnabled": self.auto_enabled, "status": g("status"), "symbol": or("symbol", Value::Null),
            "total": num(if targets > 0.0 { if pt != 0.0 && !pt.is_nan() { pt } else { targets } } else { 0.0 }),
            "checked": or("checked", json!(0)), "updated": or("updated", json!(0)), "cached": or("cached", json!(0)), "deferred": or("deferred", json!(0)), "failed": or("failed", json!(0)),
            "rows": g("rows"), "requests": g("requests"), "retryAt": g("retryAt"), "lastRun": or("lastRun", Value::Null), "lastComplete": or("lastComplete", Value::Null),
            "errors": errs.into_iter().skip(n.saturating_sub(8)).collect::<Vec<_>>(), "store": self.store.dir().to_string_lossy()
        })
    }
    pub fn start(self: &Arc<Self>, symbols: &[String]) -> Value {
        let mut seen = std::collections::HashSet::new();
        let list: Vec<String> = symbols.iter().map(|s| s.to_uppercase()).filter(|s| (self.accept)(s)).filter(|s| seen.insert(s.clone())).collect();
        *self.targets.lock().unwrap() = list.clone();
        if let Some(job) = self.running.lock().unwrap().as_ref() {
            if list.is_empty() {
                job.cancel.store(true, Ordering::SeqCst);
            }
            return self.snapshot();
        }
        if !self.enabled() || !self.auto_enabled || list.is_empty() {
            return self.snapshot();
        }
        let job = Arc::new(Job { cancel: AtomicBool::new(false), symbols: list.clone() });
        *self.pass_total.lock().unwrap() = list.len() as f64;
        *self.running.lock().unwrap() = Some(job.clone());
        self.done.send_modify(|g| *g += 1);
        // JS run() is synchronous up to its first await: the pass is marked running before start() returns
        self.begin(&list[0]);
        let me = self.clone();
        tokio::spawn(async move {
            me.run(job).await;
            *me.running.lock().unwrap() = None;
            me.done.send_modify(|g| *g += 1);
        });
        self.snapshot()
    }
    pub async fn configure(self: &Arc<Self>, enabled: bool) -> Value {
        self.state.lock().unwrap().insert("enabled".into(), json!(enabled));
        let job = self.running.lock().unwrap().clone();
        if let Some(job) = job {
            job.cancel.store(true, Ordering::SeqCst);
            self.state.lock().unwrap().insert("status".into(), json!("stopping"));
            self.wait_stopped().await;
        }
        self.state.lock().unwrap().insert("status".into(), json!(if enabled { "idle" } else { "paused" }));
        let _ = self.save();
        if enabled {
            let t = self.targets.lock().unwrap().clone();
            self.start(&t);
        }
        self.snapshot()
    }
    pub fn stop(&self) {
        if let Some(j) = self.running.lock().unwrap().as_ref() {
            j.cancel.store(true, Ordering::SeqCst);
            // the app may quit before the pass has ended: the symbols since the last save would be downloaded again
            let _ = self.save();
        }
    }
    pub fn running(&self) -> bool {
        self.running.lock().unwrap().is_some()
    }
    pub async fn wait_stopped(&self) {
        let mut rx = self.done.subscribe();
        while self.running() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }
    async fn wait(&self, job: &Job, ms: f64) {
        let mut n = 0.0;
        while n < ms && !job.cancel.load(Ordering::SeqCst) {
            (self.sleep)((500.0f64).min(ms - n)).await;
            n += 500.0;
        }
    }
    async fn local(&self, symbol: &str) -> Result<Value, ApiErr> {
        let key = key_for(symbol, "1d", true).map_err(ApiErr::new)?;
        if !Path::new(&self.store.dir()).join(&key).join("index.json").exists() {
            self.store.forget(&key);
        }
        self.store.read(json!({"symbol": symbol, "interval": "1d", "limit": 400, "adjusted": true})).await
    }
    fn set(&self, k: &str, v: Value) {
        self.state.lock().unwrap().insert(k.into(), v);
    }
    fn inc(&self, k: &str, by: f64) {
        let mut s = self.state.lock().unwrap();
        let v = super::hub_common::to_num(s.get(k)) + by;
        s.insert(k.into(), num(v));
    }
    fn record(&self, symbol: &str) -> Option<Map<String, Value>> {
        self.state.lock().unwrap().get("records").and_then(|r| r.get(symbol)).and_then(|r| r.as_object()).cloned()
    }
    fn set_record(&self, symbol: &str, rec: Map<String, Value>) {
        let mut s = self.state.lock().unwrap();
        if !s.get("records").is_some_and(|r| r.is_object()) {
            s.insert("records".into(), json!({}));
        }
        s.get_mut("records").unwrap().as_object_mut().unwrap().insert(symbol.into(), Value::Object(rec));
    }
    /// `{...s.records[symbol], ...patch}`
    fn patch_record(&self, symbol: &str, patch: &[(&str, Value)]) {
        let mut r = self.record(symbol).unwrap_or_default();
        for (k, v) in patch {
            r.insert((*k).into(), v.clone());
        }
        self.set_record(symbol, r);
    }
    fn push_error(&self, e: Value) {
        let mut s = self.state.lock().unwrap();
        let mut errs = s.get("errors").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        errs.push(e);
        let n = errs.len();
        s.insert("errors".into(), Value::Array(errs.into_iter().skip(n.saturating_sub(20)).collect()));
    }
    fn complete_only(list: &[Value], market: &str, done: &str) -> Result<Vec<Value>, String> {
        let ts: Vec<Value> = list.iter().map(|c| c.get("timestamp").cloned().unwrap_or(Value::Null)).collect();
        let (flags, _) = yd::complete_flags(&ts, market, done).map_err(|e| err_text(&e))?;
        Ok(list.iter().zip(flags).filter(|(_, f)| *f).map(|(c, _)| c.clone()).collect())
    }
    /// the synchronous start of JS run(): counters reset and the first symbol named (local() awaits only after that)
    fn begin(&self, first: &str) {
        let now = self.now();
        let mut s = self.state.lock().unwrap();
        for (k, v) in [("status", json!("running")), ("checked", json!(0)), ("updated", json!(0)), ("cached", json!(0)), ("deferred", json!(0)), ("failed", json!(0)), ("retryAt", Value::Null), ("lastRun", num(now))] {
            s.insert(k.into(), v);
        }
        s.insert("symbol".into(), json!(first));
    }
    /// A pass that was cut off (quit, pause) goes on with the symbols it had not reached: the ones checked in the last 24 h come after them.
    fn unchecked_first(&self, symbols: &[String]) -> Vec<String> {
        let now = self.now();
        let recent = |s: &String| self.record(s).and_then(|r| r.get("checkedAt").and_then(|v| v.as_f64())).is_some_and(|at| now - at < 24.0 * 3600000.0);
        let (after, mut first): (Vec<String>, Vec<String>) = symbols.iter().cloned().partition(recent);
        first.extend(after);
        first
    }
    async fn run(self: &Arc<Self>, job: Arc<Job>) {
        if let Err(message) = self.run_inner(&job).await {
            let now = self.now();
            self.set("status", json!("error"));
            let mut s = self.state.lock().unwrap();
            let mut errs = s.get("errors").and_then(|e| e.as_array()).cloned().unwrap_or_default();
            errs.push(json!({"at": num(now), "message": crate::jsutil::slice16(&message, 180)}));
            s.insert("errors".into(), Value::Array(errs));
        }
        self.set("symbol", Value::Null);
        self.set("retryAt", Value::Null);
        let _ = self.save();
    }
    async fn run_inner(self: &Arc<Self>, job: &Arc<Job>) -> Result<(), String> {
        let cancel = || job.cancel.load(Ordering::SeqCst);
        let mut streak = 0.0f64;
        for symbol in self.unchecked_first(&job.symbols) {
            if cancel() || !self.enabled() {
                break;
            }
            if !self.targets.lock().unwrap().contains(&symbol) {
                continue;
            }
            let record = self.record(&symbol);
            let now = self.now();
            let today = yd::ny_date(now).map_err(|e| err_text(&e))?;
            let market = yd::market_of(&symbol);
            let done = yd::last_session(market, now).ok_or("Invalid time value")?;
            self.set("symbol", json!(symbol));
            let local = self.local(&symbol).await.unwrap_or(json!({"candles": []}));
            if cancel() {
                break;
            }
            let rows = Self::complete_only(local.get("candles").and_then(|c| c.as_array()).map(|v| v.as_slice()).unwrap_or(&[]), market, &done)?;
            let latest = match rows.last() {
                Some(r) => yd::day_of(r.get("timestamp").unwrap_or(&Value::Null), market).map_err(|e| err_text(&e))?,
                None => String::new(),
            };
            let rf = |k: &str| record.as_ref().and_then(|r| r.get(k)).cloned();
            let rnum = |k: &str| record.as_ref().and_then(|r| r.get(k)).and_then(|v| v.as_f64());
            let checked_at = rnum("checkedAt");
            let now = self.now();
            if !rows.is_empty() && truthy(rf("checkedAt").as_ref()) && rnum("fullVersion") == Some(FULL_VERSION) && now - checked_at.unwrap_or(f64::NAN) < 6.0 * 3600000.0 && yd::ny_date(checked_at.unwrap_or(f64::NAN)).ok().as_deref() == Some(today.as_str()) && (latest >= done || settled(&done, checked_at.unwrap_or(f64::NAN)) || now - checked_at.unwrap_or(f64::NAN) < 3600000.0) {
                self.inc("checked", 1.0);
                self.inc("cached", 1.0);
                continue;
            }
            if rnum("retryAt").is_some_and(|r| r > now) {
                self.inc("checked", 1.0);
                self.inc("deferred", 1.0);
                continue;
            }
            let full = rows.is_empty() || rnum("fullVersion") != Some(FULL_VERSION) || !truthy(rf("fullAt").as_ref()) || now - rnum("fullAt").unwrap_or(f64::NAN) >= 30.0 * 86400000.0;
            let range = if full { "full" } else if self.ensure.is_some() { "gaps" } else { "1mo" };
            let mut success = false;
            let mut attempt = 0.0;
            while attempt < 4.0 && !cancel() {
                match self.attempt(job, &symbol, market, &done, range, &record).await {
                    Ok(true) => {
                        success = true;
                        streak = 0.0;
                        break;
                    }
                    Ok(false) => break, // cancelled inside
                    Err(e) => {
                        let status = if e.status.is_finite() { e.status } else { 0.0 };
                        let now = self.now();
                        self.push_error(json!({"symbol": symbol, "at": num(now), "status": num(status), "message": crate::jsutil::slice16(&e.message, 180)}));
                        if [400.0, 404.0, 422.0].contains(&status) {
                            self.patch_record(&symbol, &[("retryAt", num(now + 24.0 * 3600000.0))]);
                            break;
                        }
                        streak += 1.0;
                        if attempt == 3.0 {
                            self.patch_record(&symbol, &[("retryAt", num(now + 6.0 * 3600000.0))]);
                            break;
                        }
                        let delay = if status == 429.0 { (15.0 * 60000.0f64).min(60000.0 * 2f64.powf(attempt)) } else { (60000.0f64).min(5000.0 * 2f64.powf(attempt)) };
                        self.set("status", json!("waiting"));
                        self.set("retryAt", num(now + delay));
                        self.save()?;
                        self.wait(job, delay).await;
                    }
                }
                attempt += 1.0;
            }
            if cancel() {
                break;
            }
            if !success {
                self.inc("failed", 1.0);
            }
            self.inc("checked", 1.0);
            self.save_soon()?;
            if streak >= 6.0 {
                let now = self.now();
                self.set("status", json!("waiting"));
                self.set("retryAt", num(now + 15.0 * 60000.0));
                self.save()?;
                self.wait(job, 15.0 * 60000.0).await;
                streak = 0.0;
            }
            self.wait(job, 1500.0).await;
        }
        let cancelled = cancel();
        let st = if cancelled { if self.enabled() { "interrupted" } else { "paused" } } else { "watching" };
        self.set("status", json!(st));
        if !cancelled {
            let now = self.now();
            self.set("lastComplete", num(now));
        }
        Ok(())
    }

    /// One try. Ok(true) = stored, Ok(false) = cancelled mid-way (JS `break` out of the attempt loop).
    async fn attempt(self: &Arc<Self>, job: &Arc<Job>, symbol: &str, market: &str, done: &str, range: &str, record: &Option<Map<String, Value>>) -> Result<bool, ApiErr> {
        let cancel = || job.cancel.load(Ordering::SeqCst);
        self.set("status", json!("running"));
        self.set("retryAt", Value::Null);
        self.save_soon().map_err(ApiErr::new)?;
        let rf = |k: &str| record.as_ref().and_then(|r| r.get(k)).cloned();
        let mut candles: Vec<Value> = vec![];
        let mut merged = Value::Null;
        let mut full_at = rf("fullAt").unwrap_or_else(undef);
        let mut got = Value::from(0);
        let mut last_date = Value::Null;
        let jc = job.clone();
        let cancelled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || jc.cancel.load(Ordering::SeqCst));
        if range == "gaps" {
            let me = self.clone();
            let opts = EnsureOpts { cancelled: cancelled.clone(), on_page: None, on_request: Some(Arc::new(move || me.inc("requests", 1.0))) };
            let r = (self.ensure.as_ref().unwrap())(json!({"symbol": symbol, "interval": "1d"}), opts).await?;
            if cancel() {
                return Ok(false);
            }
            merged = json!({"reset": r.get("reset").cloned().unwrap_or_else(undef)});
            got = r.get("added").cloned().unwrap_or_else(undef);
            self.inc("rows", super::hub_common::to_num(r.get("added")));
            last_date = r.get("last").cloned().unwrap_or_else(undef);
        } else {
            self.inc("requests", 1.0);
            let opts = if range == "full" { json!({}) } else { json!({"range": range}) };
            let fetched = (self.fetch_daily)(symbol.to_string(), opts, cancelled.clone()).await?;
            candles = Self::complete_only(fetched.as_array().map(|v| v.as_slice()).unwrap_or(&[]), market, done).map_err(ApiErr::new)?;
            if cancel() {
                return Ok(false);
            }
            if candles.is_empty() {
                return Err(ApiErr::new(t("en103.main.yahoo.noDaily", &[])));
            }
            merged = self.store.merge(json!({"symbol": symbol, "interval": "1d", "adjusted": true}), json!({"candles": candles})).await?;
            self.inc("rows", candles.len() as f64);
            got = json!(candles.len());
            if range == "full" {
                full_at = num(self.now());
            }
        }
        if truthy(merged.get("reset")) && range != "full" {
            self.patch_record(symbol, &[("fullAt", Value::Null)]);
            self.save().map_err(ApiErr::new)?;
            self.inc("requests", 1.0);
            let fetched = (self.fetch_daily)(symbol.to_string(), json!({}), cancelled.clone()).await?;
            candles = Self::complete_only(fetched.as_array().map(|v| v.as_slice()).unwrap_or(&[]), market, done).map_err(ApiErr::new)?;
            if cancel() {
                return Ok(false);
            }
            if candles.is_empty() {
                return Err(ApiErr::new(t("en103.main.yahoo.noAdj", &[])));
            }
            self.store.merge(json!({"symbol": symbol, "interval": "1d", "adjusted": true}), json!({"candles": candles})).await?;
            self.inc("rows", candles.len() as f64);
            got = json!(candles.len());
            full_at = num(self.now());
        }
        let last = if truthy(Some(&last_date)) {
            last_date
        } else if let Some(c) = candles.last() {
            Value::String(yd::day_of(c.get("timestamp").unwrap_or(&Value::Null), market).map_err(|e| ApiErr::new(e.to_string()))?)
        } else {
            rf("lastDate").unwrap_or_else(undef)
        };
        let same_full = super::hub_common::js_eq(Some(&full_at), rf("fullAt").as_ref());
        let fv = if same_full { rf("fullVersion").unwrap_or_else(undef) } else { num(FULL_VERSION) };
        let now = self.now();
        let rec = json!({"checkedAt": num(now), "lastDate": last, "rows": got, "range": range, "fullAt": full_at, "fullVersion": fv}).as_object().cloned().unwrap();
        self.set_record(symbol, rec);
        self.inc("updated", 1.0);
        Ok(true)
    }
}

#[cfg(test)]
mod settled_tests {
    #[test]
    fn a_holiday_is_not_asked_for_every_hour() {
        assert!(super::settled("2026-12-25", 1798420320000.0)); // Christmas, asked on Monday 28 December 01:12 UTC
        assert!(!super::settled("2026-12-28", 1798493400000.0)); // 21:30 UTC, just closed: the candle may come later
        assert!(!super::settled("", 1.0) && !super::settled("2026-12-25", f64::NAN));
    }
}
