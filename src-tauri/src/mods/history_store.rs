//! Port of the JS glue of `rust-host/proxy/history-store.cjs` (drop-in for root `history-store.cjs`) around
//! `penny_core::history_store::HistoryStore` (the storage logic: chunks, indexes, rollups, pins, compaction, stats).
//! Here, as in the proxy: `key_for` / retention tables (localized error), the 2 s rollup timer + `flush_rollups` loop,
//! the compaction loop over folders with the caller's hooks (`keep`, `pause`, `minute_keep_ms`, `minute_holds`,
//! `minute_lease`), the orphan sweep / backfill loops and the 30 s stats cache. Every core call is blocking and runs on
//! `tokio::task::spawn_blocking`, so async callers (IPC handlers, timers) never block the runtime.
//!
//! API (all async fns return `Result<_, String>` with the JS error text; requests are the JS objects as `serde_json::Value`):
//! - `Store::new(dir) -> Arc<Store>`; fields `dir`, `core`; settable hooks `set_minute_keep_ms(Fn(&str)->f64)`,
//!   `set_minute_holds(Fn(&str)->bool)`, `set_minute_lease(Fn(&str)->Option<f64>)` (lease end ms), `set_retention(Value)`.
//! - `read(&req)`, `read_current(&req)` -> `{candles,lastFetchedAt,revision,source:'disk'}`
//! - `merge(&req, &data)` -> `{reset,revision,invalidCandles,newIssues}` (1m: marks the rollup, 2 s timer)
//! - `mark_rollup(symbol, adjusted, months)`, `flush_rollups()`, `roll_key(symbol, adjusted)`, `roll_index(key)`,
//!   `roll_data(key, &info)`, `build_rollup(key, months)`, `build_rollup_now(key, months, now)`
//! - `merge_rollup_bars(&req, &bars)` -> months written, `writer_edge(..)`, `read_rollup(&req)` -> rows array
//! - `backfill_rollups(pause)` -> `{built}`, `sweep_orphans(min_age, now, pause)` -> `{files,bytes}`
//! - `compact_minutes(CompactOpts)` -> `{minuteCut,quarterCut,hourCut,months,freedBytes,pruned,failed?}`
//! - `read_pins()`, `add_pin(..)`, `Store::is_pinned(..)`, `coverage(symbol)` (+ localized `note`), `retention_estimate()`
//! - `stats()` (30 s cache, one refresh at a time), `stats_uncached()`, `clear()`, `drop_rollup(..)`, `rewrite_series(key)`
//! - free fns `key_for(&req)`, `retention_level(&v)`, `retention_of(&v)`, `RETENTION`, `MINUTE_RETAIN_MONTHS`, `INTRADAY_KEEP_MONTHS`
//!
//! Differences: `flush_rollups` runs its loop in a spawned task (a caller that stops waiting does not stop it);
//! the clock is `Date.now()` unless `PENNY_FIXED_NOW_MS` freezes it (contract tests; the core's own `lastFetchedAt` /
//! split cutoff always use the real clock, as the proxy's Rust core does).
use super::main_locale::t;
use super::market_common::truthy;
use crate::jsutil::js_string;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use penny_core::history_store::{self as core, util::parse_date, HistoryStore, MergeReq, ReadReq, RollData};
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};

pub const MINUTE_RETAIN_MONTHS: u32 = 6;
pub const INTRADAY_KEEP_MONTHS: u32 = 24;
/// `RETENTION[level] = {quarterMonths, krMinuteDays}`
pub const RETENTION: [(u32, i64, i64); 3] = [(1, 24, 61), (2, 60, 183), (3, 120, 366)];

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
/// `pause()` callbacks of the long loops (`() => Promise`).
pub type Pause = Arc<dyn Fn() -> BoxFut<()> + Send + Sync>;
/// `keep(symbol, kind)` of compactMinutes (`kind` '1m' | '30m').
pub type Keep = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// `Date.now()` (frozen by `PENNY_FIXED_NOW_MS` in contract tests).
pub fn now_ms() -> f64 {
    super::market_common::now_ms()
}

/// `Number(v)` with `undefined` (None) -> NaN.
pub fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(x) if crate::ipc::is_undef(x) => f64::NAN,
        Some(x) => super::ui_common::to_number(x),
    }
}
/// `Date.parse(v)` (non-strings go through `String(v)`).
pub fn date_parse(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::String(s)) => parse_date(s),
        Some(x) => parse_date(&js_string(x)),
    }
}
/// JS number as a JSON value (integral -> integer so it prints like JS).
pub fn num(f: f64) -> Value {
    super::ui_common::num(f)
}

/// Core errors carry `@@<l10n key>`; the proxy turned them into the localized text.
pub fn map_err(e: impl std::fmt::Display) -> String {
    let m = e.to_string();
    match m.strip_prefix("@@") {
        Some(k) => t(k, &[]),
        None => m,
    }
}

async fn blocking<T: Send + 'static, E: std::fmt::Display + Send + 'static>(f: impl FnOnce() -> Result<T, E> + Send + 'static) -> Result<T, String> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r.map_err(map_err),
        Err(e) => Err(e.to_string()),
    }
}

fn adjusted_default(req: &Value) -> bool {
    // `{adjusted=true}` destructuring: only undefined takes the default
    match req.get("adjusted") {
        None => true,
        Some(v) => truthy(v),
    }
}

/// `keyFor({symbol, interval, adjusted=true})` (throws the localized check message).
pub fn key_for(req: &Value) -> Result<String, String> {
    let sym = req.get("symbol").filter(|v| truthy(v)).map(js_string).unwrap_or_default();
    let interval = match req.get("interval") {
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    core::key_for(&sym, interval, adjusted_default(req)).map_err(map_err)
}
pub fn retention_level(v: &Value) -> i64 {
    let n = js_number(Some(v));
    if n == 1.0 || n == 2.0 || n == 3.0 {
        n as i64
    } else {
        1
    }
}
/// `retentionOf(v)` -> `{quarterMonths, krMinuteDays}`
pub fn retention_of(v: &Value) -> Value {
    let (q, k) = core::retention_of(retention_level(v));
    json!({"quarterMonths": q, "krMinuteDays": k})
}

fn read_args(req: &Value) -> Result<ReadReq, String> {
    key_for(req)?;
    let before = match req.get("before") {
        Some(b) if truthy(b) => date_parse(Some(b)),
        _ => f64::INFINITY,
    };
    Ok(ReadReq {
        symbol: js_string(req.get("symbol").unwrap_or(&Value::Null)).to_uppercase(),
        interval: req["interval"].as_str().unwrap_or("").to_string(),
        adjusted: req.get("adjusted").map_or(true, truthy),
        before,
        limit: js_number(req.get("limit")),
    })
}

#[derive(Default)]
struct Roll {
    /// insertion-ordered Map<key, Set<month>>
    dirty: Vec<(String, Vec<String>)>,
    timer: bool,
}
fn add_months(dirty: &mut Vec<(String, Vec<String>)>, key: &str, months: &[String]) {
    let i = match dirty.iter().position(|(k, _)| k == key) {
        Some(i) => i,
        None => {
            dirty.push((key.to_string(), vec![]));
            dirty.len() - 1
        }
    };
    for m in months {
        if !dirty[i].1.contains(m) {
            dirty[i].1.push(m.clone());
        }
    }
}

type SharedRes<T> = Shared<BoxFuture<'static, Result<T, String>>>;

#[derive(Default)]
struct Stats {
    cache: Option<(f64, Value)>,
    pending: Option<SharedRes<Value>>,
}

pub struct Store {
    pub dir: PathBuf,
    pub core: Arc<HistoryStore>,
    retention: Mutex<Value>,
    minute_keep_ms: RwLock<Option<Arc<dyn Fn(&str) -> f64 + Send + Sync>>>,
    minute_holds: RwLock<Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>>,
    minute_lease: RwLock<Option<Arc<dyn Fn(&str) -> Option<f64> + Send + Sync>>>,
    roll: Mutex<Roll>,
    flushing: Mutex<Option<SharedRes<()>>>,
    stats: Mutex<Stats>,
    /// `rollError`: the last rollup/backfill failure
    pub roll_error: Mutex<Option<String>>,
}

/// Options of `compact_minutes` (`{keep, pause, now, symbols}`).
#[derive(Default, Clone)]
pub struct CompactOpts {
    pub keep: Option<Keep>,
    pub pause: Option<Pause>,
    pub now: Option<f64>,
    pub symbols: Option<Vec<String>>,
}

async fn do_pause(p: &Option<Pause>) {
    if let Some(p) = p {
        p().await;
    }
}

impl Store {
    pub fn new(dir: &Path) -> Arc<Store> {
        core::set_note_sink(crate::host::log);
        let mut core = HistoryStore::new(&dir.to_string_lossy());
        core.packs = true;
        let core = Arc::new(core);
        Arc::new(Store {
            dir: core.dir.clone(),
            core,
            retention: Mutex::new(Value::Null),
            minute_keep_ms: RwLock::new(None),
            minute_holds: RwLock::new(None),
            minute_lease: RwLock::new(None),
            roll: Mutex::new(Roll::default()),
            flushing: Mutex::new(None),
            stats: Mutex::new(Stats::default()),
            roll_error: Mutex::new(None),
        })
    }
    // ---- hooks owned by toss-backend / HistoryCoverage ----
    /// `store.retention = level` (raw settings value; `retention_level` normalises it).
    pub fn set_retention(&self, v: Value) {
        *self.retention.lock().unwrap() = v;
    }
    pub fn retention(&self) -> Value {
        self.retention.lock().unwrap().clone()
    }
    /// `store.minuteKeepMs = symbol => ms`
    pub fn set_minute_keep_ms(&self, f: Option<Arc<dyn Fn(&str) -> f64 + Send + Sync>>) {
        *self.minute_keep_ms.write().unwrap() = f;
    }
    /// `store.minuteHolds` (a Set of symbols): `has(symbol)`
    pub fn set_minute_holds(&self, f: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>) {
        *self.minute_holds.write().unwrap() = f;
    }
    /// `store.minuteLease` (a Map symbol -> lease end ms): `get(symbol)`
    pub fn set_minute_lease(&self, f: Option<Arc<dyn Fn(&str) -> Option<f64> + Send + Sync>>) {
        *self.minute_lease.write().unwrap() = f;
    }

    pub fn forget(&self, key: &str) {
        self.core.forget(key);
    }
    pub fn forget_all(&self) {
        self.core.forget_all();
    }
    pub async fn manifest(&self, key: &str) -> Result<Value, String> {
        let (c, k) = (self.core.clone(), key.to_string());
        blocking(move || c.manifest(&k).map(|e| (*e).clone())).await
    }
    pub async fn read(&self, req: &Value) -> Result<Value, String> {
        let r = read_args(req)?;
        let c = self.core.clone();
        blocking(move || c.read(&r).map(|o| o.to_value())).await
    }
    pub async fn read_current(&self, req: &Value) -> Result<Value, String> {
        let r = read_args(req)?;
        let c = self.core.clone();
        blocking(move || c.read_current(&r).map(|o| o.to_value())).await
    }
    pub async fn merge(self: &Arc<Self>, req: &Value, data: &Value) -> Result<Value, String> {
        key_for(req)?;
        let candles: Vec<Value> = match data.get("candles") {
            Some(Value::Array(a)) => a.clone(),
            _ => vec![],
        };
        let interval = req["interval"].as_str().unwrap_or("").to_string();
        let m = MergeReq {
            symbol: js_string(req.get("symbol").unwrap_or(&Value::Null)).to_uppercase(),
            interval: interval.clone(),
            key_adjusted: req.get("adjusted").map_or(true, truthy),
            adjust_check: req.get("adjusted") != Some(&Value::Bool(false)),
            skip_adjust_check: req.get("skipAdjustCheck").is_some_and(truthy),
        };
        let c = self.core.clone();
        let r = blocking(move || c.merge(&m, &candles)).await?;
        if interval == "1m" {
            let months: Vec<String> = r["months"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let sym = js_string(req.get("symbol").unwrap_or(&Value::Null));
            self.mark_rollup(&sym, req.get("adjusted") != Some(&Value::Bool(false)), &months);
        }
        Ok(json!({"reset": r["reset"], "revision": r["revision"], "invalidCandles": r["invalidCandles"], "newIssues": r["newIssues"]}))
    }
    /// `sweepOrphans({minAge=3600000, now=Date.now(), pause})`
    pub async fn sweep_orphans(&self, min_age: Option<f64>, now: Option<f64>, pause: Option<Pause>) -> Value {
        let (min_age, now) = (min_age.unwrap_or(3_600_000.0), now.unwrap_or_else(now_ms));
        let (mut files, mut bytes) = (0u64, 0u64);
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return json!({"files": 0, "bytes": 0}) };
        let entries: Vec<(String, bool, bool)> = rd.flatten().map(|e| {
            let ft = e.file_type().ok();
            (e.file_name().to_string_lossy().to_string(), ft.is_some_and(|f| f.is_file()), ft.is_some_and(|f| f.is_dir()))
        }).collect();
        for (name, is_file, is_dir) in entries {
            let c = self.core.clone();
            let (f, b, paused) = tokio::task::spawn_blocking(move || c.sweep_item(&name, is_file, is_dir, min_age, now)).await.unwrap_or((0, 0, false));
            files += f;
            bytes += b;
            if paused {
                do_pause(&pause).await;
            }
        }
        if files > 0 {
            self.stats.lock().unwrap().cache = None;
        }
        json!({"files": files, "bytes": bytes})
    }

    // ---- rollups ----
    pub fn roll_key(&self, symbol: &str, adjusted: bool) -> String {
        core::roll_key(symbol, adjusted)
    }
    /// `markRollup(req, months)`: remembers the months and flushes them 2 s later (one timer at a time).
    pub fn mark_rollup(self: &Arc<Self>, symbol: &str, adjusted: bool, months: &[String]) {
        let key = self.roll_key(symbol, adjusted);
        let start = {
            let mut r = self.roll.lock().unwrap();
            add_months(&mut r.dirty, &key, months);
            !std::mem::replace(&mut r.timer, true)
        };
        if start {
            let me = self.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
                me.roll.lock().unwrap().timer = false;
                if let Err(e) = me.flush_rollups().await {
                    *me.roll_error.lock().unwrap() = Some(e);
                }
            });
        }
    }
    /// One flush at a time; a second caller waits for the running one (same result).
    pub async fn flush_rollups(self: &Arc<Self>) -> Result<(), String> {
        let (task, mine) = {
            let mut g = self.flushing.lock().unwrap();
            match &*g {
                Some(f) => (f.clone(), false),
                None => {
                    let me = self.clone();
                    let h = tauri::async_runtime::spawn(async move { me.flush_loop().await });
                    let f: SharedRes<()> = async move { h.await.unwrap_or_else(|e| Err(e.to_string())) }.boxed().shared();
                    *g = Some(f.clone());
                    (f, true)
                }
            }
        };
        let r = task.clone().await;
        if mine {
            let mut g = self.flushing.lock().unwrap();
            if g.as_ref().is_some_and(|f| f.ptr_eq(&task)) {
                *g = None;
            }
        }
        r
    }
    /// A series that fails goes back to the waiting list after the others are done; the first error is returned at the end.
    async fn flush_loop(self: &Arc<Self>) -> Result<(), String> {
        let (mut failed, mut first): (Vec<(String, Vec<String>)>, Option<String>) = (vec![], None);
        loop {
            let next = {
                let mut r = self.roll.lock().unwrap();
                if r.dirty.is_empty() {
                    None
                } else {
                    Some(r.dirty.remove(0))
                }
            };
            let Some((key, months)) = next else {
                let mut r = self.roll.lock().unwrap();
                for (key, months) in &failed {
                    add_months(&mut r.dirty, key, months);
                }
                return first.map_or(Ok(()), Err);
            };
            let run = async {
                self.build_rollup(&key, Some(months.clone())).await?;
                let sym = key.split("--").next().unwrap_or("").to_string();
                self.compact_minutes(CompactOpts { symbols: Some(vec![sym]), ..Default::default() }).await?;
                Ok::<(), String>(())
            };
            if let Err(e) = run.await {
                *self.roll_error.lock().unwrap() = Some(e.clone());
                first.get_or_insert(e);
                failed.push((key, months));
            }
        }
    }
    /// Err = the index exists but cannot be used (nothing may be written to that series then).
    pub fn roll_index(&self, key: &str) -> Result<Value, String> {
        self.core.roll_index(key).map_err(map_err)
    }
    /// For reads: an unusable index shows nothing.
    pub fn roll_index_read(&self, key: &str) -> Value {
        self.core.roll_index_read(key)
    }
    /// None = the month's file is gone (the store notes it and leaves the month out from then on).
    pub async fn roll_month(&self, key: &str, month: &str, info: &Value) -> Result<Option<Arc<RollData>>, String> {
        let (c, k, m, i) = (self.core.clone(), key.to_string(), month.to_string(), info.clone());
        blocking(move || c.roll_month(&k, &m, &i)).await
    }
    pub async fn roll_data(&self, key: &str, info: &Value) -> Result<Arc<RollData>, String> {
        let (c, k, i) = (self.core.clone(), key.to_string(), info.clone());
        blocking(move || c.roll_data(&k, &i)).await
    }
    /// months None = 'all'
    pub async fn build_rollup(&self, key: &str, months: Option<Vec<String>>) -> Result<(), String> {
        self.build_rollup_now(key, months, now_ms()).await
    }
    pub async fn build_rollup_now(&self, key: &str, months: Option<Vec<String>>, now: f64) -> Result<(), String> {
        let (c, k) = (self.core.clone(), key.to_string());
        blocking(move || c.build_rollup(&k, months.as_deref(), now)).await
    }
    /// `mergeRollupBars({symbol, adjusted=true, interval='30m', writer='remote'}, bars)` -> number of months written.
    pub async fn merge_rollup_bars(&self, req: &Value, bars: &Value) -> Result<Value, String> {
        let s = |k: &str, d: &str| match req.get(k) {
            None => d.to_string(),
            Some(v) => js_string(v),
        };
        let (symbol, interval, writer, adjusted) = (s("symbol", "undefined"), s("interval", "30m"), s("writer", "remote"), adjusted_default(req));
        let rows: Vec<Vec<Value>> = bars.as_array().map(|a| a.iter().map(|r| r.as_array().cloned().unwrap_or_default()).collect()).unwrap_or_default();
        let c = self.core.clone();
        blocking(move || c.merge_rollup_bars(&symbol, adjusted, &interval, &writer, &rows).map(|n| json!(n))).await
    }
    pub async fn writer_edge(&self, symbol: &str, writer: &str, interval: &str, adjusted: bool) -> Option<f64> {
        let (c, s, w, i) = (self.core.clone(), symbol.to_string(), writer.to_string(), interval.to_string());
        tokio::task::spawn_blocking(move || c.writer_edge(&s, &w, &i, adjusted)).await.ok().flatten()
    }
    /// `readRollup({symbol, interval, adjusted=true, before=Infinity, limit=500})` -> rows `[t,o,h,l,c,v,wickHigh,wickLow]`
    pub async fn read_rollup(&self, req: &Value) -> Result<Value, String> {
        let text = self.read_rollup_text(req).await?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }
    /// `read_rollup` as the JSON text the core builds (the page channel passes it on without parsing).
    pub async fn read_rollup_text(&self, req: &Value) -> Result<String, String> {
        let symbol = req.get("symbol").map(js_string).unwrap_or_else(|| "undefined".into());
        let interval = req.get("interval").map(js_string).unwrap_or_else(|| "undefined".into());
        let adjusted = adjusted_default(req);
        let before = match req.get("before") {
            None => f64::INFINITY,
            b => js_number(b),
        };
        let limit = match req.get("limit") {
            None => 500.0,
            l => js_number(l),
        };
        let c = self.core.clone();
        blocking(move || c.read_rollup(&symbol, &interval, adjusted, before, limit)).await
    }
    /// `backfillRollups({pause})` -> `{built}`
    pub async fn backfill_rollups(&self, pause: Option<Pause>) -> Value {
        let mut built = 0;
        let names: Vec<String> = std::fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        for name in names {
            if !is_series(&name, "1m") {
                continue;
            }
            let c = self.core.clone();
            match blocking(move || c.backfill_step(&name)).await {
                Ok(true) => {
                    built += 1;
                    do_pause(&pause).await;
                }
                Ok(false) => {}
                Err(e) => *self.roll_error.lock().unwrap() = Some(e),
            }
        }
        json!({"built": built})
    }
    // ---- pins ----
    pub async fn read_pins(&self) -> Value {
        let c = self.core.clone();
        Value::Array(tokio::task::spawn_blocking(move || c.read_pins()).await.unwrap_or_default())
    }
    pub async fn add_pin(&self, symbol: &str, kind: &str, from: &str, to: &str) -> Result<Value, String> {
        let (c, a, b, f, tt) = (self.core.clone(), symbol.to_string(), kind.to_string(), from.to_string(), to.to_string());
        blocking(move || c.add_pin(&a, &b, &f, &tt)).await
    }
    pub fn is_pinned(pins: &[Value], symbol: &str, month: &str, kinds: &[&str]) -> bool {
        pins.iter().any(|p| p["symbol"].as_str() == Some(symbol) && p["kind"].as_str().is_some_and(|k| kinds.contains(&k)) && p["from"].as_str().is_some_and(|f| f <= month) && p["to"].as_str().is_some_and(|x| month <= x))
    }
    pub async fn coverage(&self, symbol: &str) -> Result<Value, String> {
        let (c, s) = (self.core.clone(), symbol.to_string());
        let mut r = blocking(move || c.coverage(&s)).await?;
        if let Value::Object(m) = &mut r {
            m.insert("note".into(), json!(t("en103.main.histstore.note", &[])));
        }
        Ok(r)
    }
    pub async fn retention_estimate(&self) -> Value {
        let c = self.core.clone();
        tokio::task::spawn_blocking(move || c.retention_estimate()).await.unwrap_or(Value::Null)
    }
    /// `compactMinutes({keep, pause, now, symbols})`: Rust core does one folder per call; the loop, pauses and hooks are here.
    pub async fn compact_minutes(&self, o: CompactOpts) -> Result<Value, String> {
        let now = o.now.unwrap_or_else(now_ms);
        let level = retention_level(&self.retention());
        let (minute_cut, quarter_cut, hour_cut) = HistoryStore::compact_plan(now, level);
        let keep = |s: &str, k: &str| o.keep.as_ref().is_some_and(|f| f(s, k));
        let list = |mid: &str| -> Vec<String> {
            match &o.symbols {
                Some(s) => s.iter().flat_map(|x| [format!("{x}--{mid}--adjusted"), format!("{x}--{mid}--original")]).collect(),
                None => std::fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect(),
            }
        };
        let (mut months, mut freed, mut pruned) = (0i64, 0f64, 0i64);
        // a series that cannot be compacted is logged and listed in `failed`; the others still are
        let mut failed: Vec<String> = vec![];
        let mut fail = |name: String, e: String| {
            self.core.forget(&name);
            self.core.note(&format!("{name}: compaction failed: {e}"));
            failed.push(name);
        };
        for name in list("1m") {
            let Some(sym) = series_symbol(&name, "1m") else { continue };
            let holds = self.minute_holds.read().unwrap().clone();
            let lease = self.minute_lease.read().unwrap().clone();
            let keep_fn = self.minute_keep_ms.read().unwrap().clone();
            let skip = holds.is_some_and(|h| h(&sym)) || lease.and_then(|l| l(&sym)).is_some_and(|x| x > now) || keep(&sym, "1m");
            let keep_ms = keep_fn.map(|f| f(&sym)).filter(|x| !x.is_nan()).unwrap_or(0.0);
            let c = self.core.clone();
            let n = name.clone();
            match blocking(move || c.compact_minute_series(&n, now, keep_ms, skip)).await {
                Ok((m, f)) => {
                    months += m;
                    freed += f;
                }
                Err(e) => fail(name, e),
            }
            do_pause(&o.pause).await;
        }
        // Include rollup directories created above, not just those present before minute migration.
        for name in list("rollup") {
            let Some(sym) = series_symbol(&name, "rollup") else { continue };
            let k30 = keep(&sym, "30m");
            let c = self.core.clone();
            let n = name.clone();
            match blocking(move || c.compact_rollup_series(&n, level, now, k30)).await {
                Ok(p) => pruned += p,
                Err(e) => fail(name, e),
            }
            do_pause(&o.pause).await;
        }
        self.stats.lock().unwrap().cache = None;
        let mut out = json!({"minuteCut": num(minute_cut), "quarterCut": num(quarter_cut), "hourCut": num(hour_cut), "months": months, "freedBytes": num(freed), "pruned": pruned});
        if !failed.is_empty() {
            out["failed"] = json!(failed);
        }
        Ok(out)
    }
    pub async fn drop_rollup(&self, symbol: &str, adjusted: bool) -> Result<(), String> {
        let (c, s) = (self.core.clone(), symbol.to_string());
        blocking(move || c.drop_rollup(&s, adjusted)).await
    }
    /// The download dialog polls stats; a result younger than 30 s is reused, an older one is returned while it refreshes.
    pub async fn stats(self: &Arc<Self>) -> Result<Value, String> {
        let now = now_ms();
        let (pending, stale) = {
            let mut s = self.stats.lock().unwrap();
            if let Some((at, v)) = &s.cache {
                if now - at < 30000.0 {
                    return Ok(v.clone());
                }
            }
            if s.pending.is_none() {
                let me = self.clone();
                let h = tauri::async_runtime::spawn(async move {
                    let v = me.stats_uncached().await;
                    let mut s = me.stats.lock().unwrap();
                    s.cache = Some((now_ms(), v.clone()));
                    s.pending = None;
                    Ok::<Value, String>(v)
                });
                s.pending = Some(async move { h.await.unwrap_or_else(|e| Err(e.to_string())) }.boxed().shared());
            }
            (s.pending.clone(), s.cache.as_ref().map(|c| c.1.clone()))
        };
        match stale {
            Some(v) => Ok(v),
            None => pending.expect("pending").await,
        }
    }
    pub async fn stats_uncached(&self) -> Value {
        let c = self.core.clone();
        tokio::task::spawn_blocking(move || c.stats_uncached()).await.unwrap_or(Value::Null)
    }
    pub async fn clear(self: &Arc<Self>) -> Result<Value, String> {
        let c = self.core.clone();
        blocking(move || c.clear()).await?;
        self.stats.lock().unwrap().cache = None;
        self.stats().await
    }
    pub async fn rewrite_series(&self, key: &str) -> Result<Value, String> {
        let (c, k) = (self.core.clone(), key.to_string());
        blocking(move || c.rewrite_series(&k).map(|n| json!(n))).await
    }
}

/// `/^(.+)--<mid>--(adjusted|original)$/` -> the symbol part
pub fn series_symbol(name: &str, mid: &str) -> Option<String> {
    let rest = name.strip_suffix("--adjusted").or_else(|| name.strip_suffix("--original"))?;
    let sym = rest.strip_suffix(&format!("--{mid}"))?;
    (!sym.is_empty()).then(|| sym.to_string())
}
fn is_series(name: &str, mid: &str) -> bool {
    series_symbol(name, mid).is_some()
}

/// Test channels (`__test:hubmd:store`), harness only: `[dir, op, ...args]` on a store of that folder.
pub(crate) async fn test_op(st: &Arc<Store>, op: &str, a: &[Value]) -> Result<Value, String> {
    let arg = |i: usize| a.get(i).cloned().unwrap_or(Value::Null);
    match op {
        "read" => st.read(&arg(0)).await,
        "readCurrent" => st.read_current(&arg(0)).await,
        "merge" => st.merge(&arg(0), &arg(1)).await,
        "flushRollups" => st.flush_rollups().await.map(|_| crate::ipc::undef()),
        "readRollup" => st.read_rollup(&arg(0)).await,
        "mergeRollupBars" => st.merge_rollup_bars(&arg(0), &arg(1)).await,
        "backfillRollups" => Ok(st.backfill_rollups(None).await),
        "coverage" => st.coverage(&js_string(&arg(0))).await,
        "retentionEstimate" => Ok(st.retention_estimate().await),
        "statsUncached" => Ok(st.stats_uncached().await),
        "stats" => st.stats().await,
        "addPin" => {
            let p = arg(0);
            st.add_pin(&js_string(&p["symbol"]), &js_string(&p["kind"]), &js_string(&p["from"]), &js_string(&p["to"])).await
        }
        "readPins" => Ok(st.read_pins().await),
        "sweepOrphans" => {
            let o = arg(0);
            Ok(st.sweep_orphans(o.get("minAge").and_then(|v| v.as_f64()), o.get("now").and_then(|v| v.as_f64()), None).await)
        }
        "compactMinutes" => {
            let o = arg(0);
            let keep_list: Vec<String> = o["keep"].as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            let keep: Option<Keep> = (!keep_list.is_empty()).then(|| Arc::new(move |s: &str, k: &str| keep_list.iter().any(|x| *x == format!("{s}|{k}"))) as Keep);
            let symbols = o["symbols"].as_array().map(|x| x.iter().map(js_string).collect());
            if let Some(r) = o.get("retention") {
                st.set_retention(r.clone());
            }
            if let Some(h) = o["holds"].as_array() {
                let h: Vec<String> = h.iter().map(js_string).collect();
                st.set_minute_holds(Some(Arc::new(move |s: &str| h.iter().any(|x| x == s))));
            }
            if let Some(m) = o["keepMs"].as_object() {
                let m: Map<String, Value> = m.clone();
                st.set_minute_keep_ms(Some(Arc::new(move |s: &str| m.get(s).and_then(|v| v.as_f64()).unwrap_or(f64::NAN))));
            }
            st.compact_minutes(CompactOpts { keep, pause: None, now: o.get("now").and_then(|v| v.as_f64()), symbols }).await
        }
        "keyFor" => key_for(&arg(0)).map(Value::String),
        "retentionOf" => Ok(retention_of(&arg(0))),
        "clear" => st.clear().await,
        _ => Err(format!("unknown op {op}")),
    }
}
