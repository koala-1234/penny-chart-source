//! Port of `history-download.cjs` (class HistoryDownload): the background download queue of daily / 1-minute pages,
//! its state file `history-download.json` (same bytes: JSON key order follows JS object insertion order, fsync + rename),
//! progress snapshot for the footer / data board, retry and cool-down rules.
//! Tasks are shared objects (`Arc<Mutex<Map>>`) like JS object references: `update()` re-lists the same task objects, so a
//! running page that finishes after an update still writes into the object that is now kept or parked.
//! `undefined` values keep their key position (JS assigns the key) and are dropped when written, kept in snapshots.
//! Hooks (request, stored, hasStored, ensure, sleep, now, hasCredentials, skipMinute) are the constructor callbacks of the JS class.
#![allow(clippy::type_complexity)]
use super::hub_common::{iso, js_eq, now_ms, num, parse_date, parse_v, set_undef, strip_undef, truthy, ApiErr, BoxFut};
use super::main_locale::l;
use crate::ipc::undef;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub type Task = Arc<Mutex<Map<String, Value>>>;
pub type ReqFn = Arc<dyn Fn(Value) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;
pub type HasStoredFn = Arc<dyn Fn(Value) -> BoxFut<Result<bool, ApiErr>> + Send + Sync>;
pub type EnsureFn = Arc<dyn Fn(Value, EnsureOpts) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;

pub use super::hub_common::EnsureOpts;

#[derive(Clone)]
pub struct Hooks {
    pub request: ReqFn,
    pub has_credentials: Arc<dyn Fn() -> bool + Send + Sync>,
    pub stored: Option<ReqFn>,
    pub has_stored: Option<HasStoredFn>,
    pub ensure: Option<EnsureFn>,
    pub sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
    pub now: Arc<dyn Fn() -> f64 + Send + Sync>,
}
impl Hooks {
    pub fn real_sleep() -> Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync> {
        Arc::new(|ms| Box::pin(async move { tokio::time::sleep(std::time::Duration::from_millis(ms.max(0.0) as u64)).await }))
    }
    pub fn real_now() -> Arc<dyn Fn() -> f64 + Send + Sync> {
        Arc::new(now_ms)
    }
}

const PAGE: usize = 200;
const HOT_MINUTE_PAGES: f64 = 300.0;
const FULL_FROM: &str = "1950-01-01";
const MINUTE_RETAIN_MONTHS: i64 = 6;
fn max_gap(interval: &str) -> f64 {
    if interval == "1d" {
        10.0 * 86400000.0
    } else {
        4.0 * 86400000.0
    }
}
/// Date.UTC(year, month - MINUTE_RETAIN_MONTHS, 1) of the UTC month of `now`
pub fn minute_floor(now: f64) -> f64 {
    let (y, m, _) = super::hub_common::civil_from_days((now / 86400000.0).floor() as i64);
    let total = y * 12 + (m - 1) - MINUTE_RETAIN_MONTHS;
    super::hub_common::days_from_civil(total.div_euclid(12), total.rem_euclid(12) + 1, 1) as f64 * 86400000.0
}
fn ny_date(now: f64) -> String {
    let tz = jiff::tz::TimeZone::get("America/New_York").unwrap_or(jiff::tz::TimeZone::UTC);
    match jiff::Timestamp::from_millisecond(now as i64) {
        Ok(ts) => ts.to_zoned(tz).strftime("%Y-%m-%d").to_string(),
        Err(_) => String::new(),
    }
}
fn s_of(m: &Map<String, Value>, k: &str) -> String {
    m.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string()
}
fn f_of(m: &Map<String, Value>, k: &str) -> f64 {
    m.get(k).and_then(|v| v.as_f64()).unwrap_or(f64::NAN)
}
fn is_status(m: &Map<String, Value>, s: &str) -> bool {
    m.get("status").and_then(|v| v.as_str()) == Some(s)
}
/// `x || 0`
fn or0(m: &Map<String, Value>, k: &str) -> f64 {
    super::hub_common::num_or0(m.get(k))
}
fn new_task(m: Map<String, Value>) -> Task {
    Arc::new(Mutex::new(m))
}
fn task_val(t: &Task) -> Value {
    Value::Object(t.lock().unwrap().clone())
}

/// storedPage(): the 200 stored bars right before the cursor are already there (returns the oldest one's time)
fn stored_page(s: Option<&Value>, t: &Map<String, Value>) -> Option<f64> {
    let s = s?;
    let times: Vec<f64> = s.get("candles").and_then(|c| c.as_array()).map(|a| a.iter().map(|c| parse_v(c.get("timestamp"))).filter(|x| x.is_finite()).collect()).unwrap_or_default();
    if times.len() < PAGE {
        return None;
    }
    let trev = t.get("revision");
    if !matches!(trev, Some(Value::Null)) && !super::hub_common::is_undef(s.get("revision")) && !js_eq(s.get("revision"), trev) {
        return None;
    }
    let mut newer = parse_v(t.get("before"));
    if !newer.is_finite() {
        return None;
    }
    let gap = max_gap(&s_of(t, "interval"));
    for i in (0..times.len()).rev() {
        if newer - times[i] > gap || times[i] >= newer {
            return None;
        }
        newer = times[i];
    }
    Some(times[0])
}

/// The state object: `head` keeps every key in JS insertion order; the task lists sit at their keys' positions.
struct St {
    head: Map<String, Value>,
    tasks: Vec<Task>,
    parked: Option<Vec<(String, Task)>>,
    daily: Option<Vec<Task>>,
}
impl St {
    fn fresh(head: Value) -> St {
        let mut head = head.as_object().cloned().unwrap_or_default();
        if !head.contains_key("tasks") {
            head.insert("tasks".into(), Value::Null);
        }
        St { head, tasks: vec![], parked: None, daily: None }
    }
    fn from_value(v: Value) -> Result<St, String> {
        let Value::Object(mut o) = v else { return Err(l("ui.e1538c8fc5d4")) };
        if !o.get("version").and_then(|v| v.as_f64()).is_some_and(|n| n == 1.0) || !o.get("tasks").is_some_and(|t| t.is_array()) {
            return Err(l("ui.e1538c8fc5d4"));
        }
        let mut st = St { head: Map::new(), tasks: vec![], parked: None, daily: None };
        for (k, v) in std::mem::take(&mut o) {
            match (k.as_str(), v) {
                ("tasks", Value::Array(a)) => {
                    st.tasks = a.into_iter().map(|t| new_task(t.as_object().cloned().unwrap_or_default())).collect();
                    st.head.insert(k, Value::Null);
                }
                ("parked", Value::Object(p)) => {
                    st.parked = Some(p.into_iter().map(|(id, t)| (id, new_task(t.as_object().cloned().unwrap_or_default()))).collect());
                    st.head.insert(k, Value::Null);
                }
                ("dailyRefresh", Value::Array(a)) => {
                    st.daily = Some(a.into_iter().map(|t| new_task(t.as_object().cloned().unwrap_or_default())).collect());
                    st.head.insert(k, Value::Null);
                }
                (_, v) => {
                    st.head.insert(k, v);
                }
            }
        }
        Ok(st)
    }
    fn to_value(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for (k, v) in &self.head {
            let x = match k.as_str() {
                "tasks" => Value::Array(self.tasks.iter().map(task_val).collect()),
                "parked" if self.parked.is_some() => Value::Object(self.parked.as_ref().unwrap().iter().map(|(id, t)| (id.clone(), task_val(t))).collect()),
                "dailyRefresh" if self.daily.is_some() => Value::Array(self.daily.as_ref().unwrap().iter().map(task_val).collect()),
                _ => v.clone(),
            };
            out.insert(k.clone(), x);
        }
        out
    }
    fn set(&mut self, k: &str, v: Value) {
        self.head.insert(k.into(), v);
    }
    fn get(&self, k: &str) -> Option<&Value> {
        self.head.get(k)
    }
    fn status(&self) -> String {
        self.head.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string()
    }
    fn user_paused(&self) -> bool {
        truthy(self.head.get("userPaused"))
    }
    fn any_pending(&self) -> bool {
        self.tasks.iter().any(|t| is_status(&t.lock().unwrap(), "pending"))
    }
    fn daily_pending(&self) -> bool {
        self.daily.as_ref().is_some_and(|d| d.iter().any(|t| is_status(&t.lock().unwrap(), "pending")))
    }
    fn push_error(&mut self, e: Value) {
        let mut errs = self.head.get("errors").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        errs.push(e);
        self.head.insert("errors".into(), Value::Array(errs));
    }
    fn set_daily(&mut self, d: Vec<Task>) {
        if !self.head.contains_key("dailyRefresh") {
            self.head.insert("dailyRefresh".into(), Value::Null);
        }
        self.daily = Some(d);
    }
}

struct Job {
    cancel: AtomicBool,
}
#[derive(Default)]
struct Counters {
    turn: f64,
    token_waits: f64,
    auto_retries: f64,
}

pub struct HistoryDownload {
    pub file: Option<PathBuf>,
    hooks: Hooks,
    st: Mutex<St>,
    running: Mutex<Option<Arc<Job>>>,
    priority: Mutex<HashSet<String>>,
    counters: Mutex<Counters>,
    save_timer: AtomicBool,
    /// skipMinute(t): Korean 1-minute tasks are filled by minute-gap instead
    pub skip_minute: Mutex<Option<Arc<dyn Fn(&Map<String, Value>) -> bool + Send + Sync>>>,
}

enum Flow {
    Next,
    Stop,
}

impl HistoryDownload {
    pub fn new(file: Option<PathBuf>, hooks: Hooks) -> Result<Arc<HistoryDownload>, String> {
        let mut st = St::fresh(json!({"version": 1, "status": "idle", "tasks": [], "pages": 0, "rows": 0, "errors": []}));
        if let Some(f) = file.as_ref().filter(|f| f.exists()) {
            let text = std::fs::read_to_string(f).map_err(|e| e.to_string())?;
            let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            st = St::from_value(v)?;
            if ["running", "waiting", "stopping"].contains(&st.status().as_str()) {
                st.set("status", json!("interrupted"));
            }
            if st.status() == "error" {
                st.set("userPaused", json!(false));
            }
        }
        Ok(Arc::new(HistoryDownload {
            file,
            hooks,
            st: Mutex::new(st),
            running: Mutex::new(None),
            priority: Mutex::new(HashSet::new()),
            counters: Mutex::new(Counters::default()),
            save_timer: AtomicBool::new(false),
            skip_minute: Mutex::new(None),
        }))
    }
    fn now(&self) -> f64 {
        (self.hooks.now)()
    }
    fn has_credentials(&self) -> bool {
        (self.hooks.has_credentials)()
    }
    pub fn running(&self) -> bool {
        self.running.lock().unwrap().is_some()
    }
    /// state as JSON (what the file holds, with `undefined` markers)
    pub fn state(&self) -> Map<String, Value> {
        self.st.lock().unwrap().to_value()
    }
    pub fn state_status(&self) -> String {
        self.st.lock().unwrap().status()
    }
    pub fn user_paused(&self) -> bool {
        self.st.lock().unwrap().user_paused()
    }
    pub fn set_user_paused(&self, v: bool) {
        self.st.lock().unwrap().set("userPaused", json!(v));
    }
    /// time of the newest recorded error (`state.errors.at(-1)?.at || 0`)
    pub fn last_error_at(&self) -> f64 {
        let st = self.st.lock().unwrap();
        st.get("errors").and_then(|e| e.as_array()).and_then(|a| a.last()).map(|e| super::hub_common::num_or0(e.get("at"))).unwrap_or(0.0)
    }
    /// symbols of the 1-minute tasks (toss-backend krMinuteSymbols)
    pub fn task_list(&self) -> Vec<Map<String, Value>> {
        self.st.lock().unwrap().tasks.iter().map(|t| t.lock().unwrap().clone()).collect()
    }
    pub fn priority_list(&self) -> Vec<String> {
        self.priority.lock().unwrap().iter().cloned().collect()
    }
    pub fn priority_size(&self) -> usize {
        self.priority.lock().unwrap().len()
    }
    pub fn priority_has(&self, s: &str) -> bool {
        self.priority.lock().unwrap().contains(s)
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(file) = &self.file else { return Ok(()) };
        let text = serde_json::to_string(&strip_undef(&Value::Object(self.state()))).map_err(|e| e.to_string())?;
        super::hub_common::write_atomic(file, &text, true).map_err(|e| e.to_string())
    }
    /// per-page progress is coalesced (10 s: the file lists every task; pages fetched again after a crash merge to the same rows)
    fn save_soon(self: &Arc<Self>) {
        if self.save_timer.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            me.save_timer.store(false, Ordering::SeqCst);
            let _ = me.save();
        });
    }

    /// snapshot(): one pass over the tasks (the footer polls it every 2 s)
    pub fn snapshot(&self) -> Value {
        let st = self.st.lock().unwrap();
        let full = super::history_packs::relabel(st.to_value());
        let mut rest = full.clone();
        rest.shift_remove("tasks");
        rest.shift_remove("parked");
        rest.shift_remove("dailyRefresh");
        let now = self.now();
        let floor = minute_floor(now);
        let span = now - floor;
        let (mut done, mut skipped, mut pending, mut received) = (0.0, 0.0, 0.0, 0.0);
        let mut by_symbol: Vec<(String, bool, bool)> = vec![];
        let mut by_index: std::collections::HashMap<String, usize> = Default::default();
        let mut lanes = Map::new();
        let tasks: Vec<Map<String, Value>> = st.tasks.iter().map(|t| t.lock().unwrap().clone()).collect();
        for t in &tasks {
            let sym = s_of(t, "symbol");
            let interval = s_of(t, "interval");
            let kr = sym.starts_with(|c: char| c.is_ascii_digit()) || sym == "KOSPI" || sym == "KOSDAQ";
            let lk = format!("{}{}", interval_js(t), if kr { "|KR" } else { "|US" });
            let ln = lanes.entry(lk).or_insert_with(|| json!({"total": 0, "done": 0, "skipped": 0})).as_object_mut().unwrap();
            let inc = |ln: &mut Map<String, Value>, k: &str, by: f64| {
                let v = ln.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0) + by;
                ln.insert(k.into(), num(v));
            };
            inc(ln, "total", 1.0);
            if is_status(t, "done") {
                inc(ln, "done", 1.0);
            } else if is_status(t, "pending") && truthy(t.get("topUp")) {
                inc(ln, "done", 1.0);
                inc(ln, "topUp", 1.0);
            } else if is_status(t, "skipped") {
                inc(ln, "skipped", 1.0);
            }
            if interval == "1m" {
                if f_of(t, "pages") > 0.0 || f_of(t, "diskPages") > 0.0 || truthy(t.get("oldest")) || !is_status(t, "pending") {
                    inc(ln, "started", 1.0);
                }
                let o = parse_v(t.get("oldest"));
                let r = if is_status(t, "done") || is_status(t, "skipped") {
                    1.0
                } else if o.is_finite() && span > 0.0 {
                    ((now - o) / span).clamp(0.0, 1.0).max(0.0)
                } else {
                    0.0
                };
                inc(ln, "reach", r);
            }
            if f_of(t, "rows") > 0.0 || f_of(t, "diskPages") > 0.0 {
                received += 1.0;
            }
            if is_status(t, "done") {
                done += 1.0;
            } else if is_status(t, "skipped") {
                skipped += 1.0;
            } else if is_status(t, "pending") {
                pending += 1.0;
            }
            let i = *by_index.entry(sym.clone()).or_insert_with(|| {
                by_symbol.push((sym.clone(), true, false));
                by_symbol.len() - 1
            });
            if !is_status(t, "done") {
                by_symbol[i].1 = false;
            }
            if f_of(t, "pages") > 0.0 || !is_status(t, "pending") {
                by_symbol[i].2 = true;
            }
        }
        for ln in lanes.values_mut() {
            let o = ln.as_object_mut().unwrap();
            if let Some(reach) = o.get("reach").and_then(|v| v.as_f64()) {
                let total = o.get("total").and_then(|v| v.as_f64()).unwrap_or(0.0);
                o.insert("progress".into(), num(reach / total));
                o.shift_remove("reach");
            }
        }
        let started = by_symbol.iter().filter(|x| x.2).count();
        let completed_symbols = by_symbol.iter().filter(|x| x.1).count();
        let cur_sym = st.get("symbol").cloned();
        let cur_int = st.get("interval").cloned();
        let daily: Vec<Map<String, Value>> = st.daily.as_ref().map(|d| d.iter().map(|t| t.lock().unwrap().clone()).collect()).unwrap_or_default();
        let current = daily.iter().chain(tasks.iter()).find(|t| js_eq(t.get("symbol"), cur_sym.as_ref()) && js_eq(t.get("interval"), cur_int.as_ref()) && is_status(t, "pending"));
        let n = tasks.len() as f64;
        let mut out = rest.clone();
        out.insert("lanes".into(), Value::Object(lanes));
        let date = st.get("dailyRefreshDate").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null);
        out.insert("freshDaily".into(), json!({"date": date, "total": daily.len(), "done": daily.iter().filter(|t| is_status(t, "done")).count()}));
        out.insert("errors".into(), st.get("errors").cloned().filter(|v| v.is_array()).unwrap_or(json!([])));
        out.insert("sources".into(), rest.get("sources").cloned().unwrap_or_else(undef));
        out.insert("completed".into(), num(done));
        out.insert("total".into(), num(n));
        out.insert("received".into(), num(received));
        out.insert("coveragePercent".into(), num(if n > 0.0 { received / n * 100.0 } else { 0.0 }));
        out.insert("skipped".into(), num(skipped));
        out.insert("symbols".into(), num(by_symbol.len() as f64));
        out.insert("startedSymbols".into(), num(started as f64));
        out.insert("completedSymbols".into(), num(completed_symbols as f64));
        out.insert("current".into(), current.map(|c| Value::Object(c.clone())).unwrap_or_else(undef));
        out.insert("canResume".into(), json!(pending > 0.0));
        out.insert("percent".into(), num(if n > 0.0 { (done / n * 100.0).floor() } else { 0.0 }));
        Value::Object(out)
    }

    fn valid_code(s: &str) -> bool {
        !s.is_empty() && s.len() <= 20 && s.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase() || c == b'.' || c == b'-')
    }
    fn norm_list(symbols: &Value) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = vec![];
        for s in symbols.as_array().cloned().unwrap_or_default() {
            let s = super::ui_common::js_trim(&crate::jsutil::js_string(&s)).to_uppercase();
            if seen.insert(s.clone()) {
                out.push(s);
            }
        }
        out
    }
    fn norm_intervals(intervals: &Value) -> Vec<Value> {
        match intervals {
            Value::Null => vec![json!("1d"), json!("1m")],
            v if crate::ipc::is_undef(v) => vec![json!("1d"), json!("1m")],
            Value::Array(a) => a.clone(),
            Value::String(s) => s.chars().map(|c| Value::String(c.to_string())).collect(),
            _ => vec![],
        }
    }
    fn uniq_vals(v: &[Value]) -> Vec<Value> {
        let mut out: Vec<Value> = vec![];
        for x in v {
            if !out.iter().any(|y| js_eq(Some(y), Some(x))) {
                out.push(x.clone());
            }
        }
        out
    }
    fn task_lit(symbol: &str, interval: &Value, cutoff: &str) -> Task {
        new_task(json!({"symbol": symbol, "interval": interval, "before": cutoff, "status": "pending", "pages": 0, "rows": 0, "revision": null, "oldest": null}).as_object().cloned().unwrap())
    }

    /// start({symbols, intervals, label, sources})
    pub fn start(self: &Arc<Self>, req: &Value) -> Result<Value, String> {
        if self.running() {
            return Err(l("ui.8a9fdcdfbad9"));
        }
        if !self.has_credentials() {
            return Err(l("ui.d24cd6c3c08b"));
        }
        let list = Self::norm_list(req.get("symbols").unwrap_or(&Value::Null));
        let intervals = Self::norm_intervals(req.get("intervals").unwrap_or(&Value::Null));
        if list.is_empty() || list.len() > 12000 || list.iter().any(|s| !Self::valid_code(s)) || intervals.is_empty() || intervals.iter().any(|i| !matches!(i.as_str(), Some("1d") | Some("1m"))) {
            return Err(l("ui.27e412f94a8e"));
        }
        let label = match req.get("label") {
            None | Some(Value::Null) => json!(l("ui.13db2e51f24b")),
            Some(v) if crate::ipc::is_undef(v) => json!(l("ui.13db2e51f24b")),
            Some(v) => v.clone(),
        };
        let sources = match req.get("sources") {
            None | Some(Value::Null) => json!([]),
            Some(v) if crate::ipc::is_undef(v) => json!([]),
            Some(v) => v.clone(),
        };
        let now = self.now();
        let cutoff = iso(now);
        let mut st = St::fresh(json!({"version": 1, "status": "ready", "label": label, "sources": sources, "cutoff": cutoff, "startedAt": num(now), "pages": 0, "rows": 0, "errors": [], "userPaused": false, "tasks": null}));
        for interval in Self::uniq_vals(&intervals) {
            for s in &list {
                st.tasks.push(Self::task_lit(s, &interval, &cutoff));
            }
        }
        *self.st.lock().unwrap() = st;
        self.save()?;
        self.resume()
    }

    /// update({symbols, intervals, label, sources, exclude}): change the job, keep each kept symbol's progress
    pub fn update(self: &Arc<Self>, req: &Value) -> Result<Value, String> {
        if !self.has_credentials() {
            return Err(l("ui.d24cd6c3c08b"));
        }
        let list: Vec<String> = Self::norm_list(req.get("symbols").unwrap_or(&Value::Null)).into_iter().filter(|s| Self::valid_code(s)).collect();
        let intervals = Self::norm_intervals(req.get("intervals").unwrap_or(&Value::Null));
        if list.is_empty() || list.len() > 12000 || intervals.is_empty() || intervals.iter().any(|i| !matches!(i.as_str(), Some("1d") | Some("1m"))) {
            return Err(l("ui.a741568442e6"));
        }
        let label = match req.get("label") {
            None | Some(Value::Null) => json!(l("ui.c25ba285e819")),
            Some(v) if crate::ipc::is_undef(v) => json!(l("ui.c25ba285e819")),
            Some(v) => v.clone(),
        };
        let sources = match req.get("sources") {
            None | Some(Value::Null) => json!([]),
            Some(v) if crate::ipc::is_undef(v) => json!([]),
            Some(v) => v.clone(),
        };
        let exclude: HashSet<String> = req.get("exclude").and_then(|v| v.as_array()).map(|a| a.iter().map(crate::jsutil::js_string).collect()).unwrap_or_default();
        let running = self.running();
        {
            let mut st = self.st.lock().unwrap();
            let no_cut = !truthy(st.get("cutoff"));
            if running && (st.tasks.is_empty() || no_cut) {
                return Err(l("ui.8a9fdcdfbad9"));
            }
            if st.tasks.is_empty() || no_cut {
                let now = self.now();
                *st = St::fresh(json!({"version": 1, "status": "ready", "cutoff": iso(now), "startedAt": num(now), "pages": 0, "rows": 0, "errors": [], "userPaused": false, "tasks": null}));
            }
            let id_of = |t: &Task| {
                let m = t.lock().unwrap();
                format!("{}|{}", interval_js(&m), crate::jsutil::js_string(m.get("symbol").unwrap_or(&Value::Null)))
            };
            let keep: Vec<(String, Task)> = st.tasks.iter().map(|t| (id_of(t), t.clone())).collect();
            let cutoff = s_of(&st.head, "cutoff");
            let mut parked: Vec<(String, Task)> = st.parked.clone().unwrap_or_default();
            // Map semantics: keep's later duplicates win; set() on an existing key keeps its position
            let mut keep_map: Vec<(String, Task)> = vec![];
            for (id, t) in &keep {
                if let Some(e) = keep_map.iter_mut().find(|(k, _)| k == id) {
                    e.1 = t.clone();
                } else {
                    keep_map.push((id.clone(), t.clone()));
                }
            }
            for (id, t) in &keep_map {
                if exclude.contains(id) {
                    if let Some(e) = parked.iter_mut().find(|(k, _)| k == id) {
                        e.1 = t.clone();
                    } else {
                        parked.push((id.clone(), t.clone()));
                    }
                }
            }
            let pick = |id: &str| keep_map.iter().find(|(k, _)| k == id).map(|(_, t)| t.clone()).or_else(|| parked.iter().find(|(k, _)| k == id).map(|(_, t)| t.clone()));
            let mut tasks = vec![];
            for interval in Self::uniq_vals(&intervals) {
                let iv = interval.as_str().unwrap_or("");
                for s in &list {
                    let id = format!("{}|{}", iv, s);
                    if exclude.contains(&id) {
                        continue;
                    }
                    tasks.push(pick(&id).unwrap_or_else(|| Self::task_lit(s, &interval, &cutoff)));
                }
            }
            st.tasks = tasks;
            if let Some(d) = st.daily.take() {
                let sel: HashSet<String> = st.tasks.iter().filter(|t| t.lock().unwrap().get("interval").and_then(|v| v.as_str()) == Some("1d")).map(|t| s_of(&t.lock().unwrap(), "symbol")).collect();
                st.daily = Some(d.into_iter().filter(|t| sel.contains(&s_of(&t.lock().unwrap(), "symbol"))).collect());
            }
            let ids: HashSet<String> = st.tasks.iter().map(id_of).collect();
            parked.retain(|(k, _)| !ids.contains(k));
            if !st.head.contains_key("parked") {
                st.head.insert("parked".into(), Value::Null);
            }
            st.parked = Some(parked);
            st.set("label", label);
            st.set("sources", sources);
            st.set("userPaused", json!(false));
            if !running {
                let s = if st.any_pending() { "paused" } else { "complete" };
                st.set("status", json!(s));
            }
        }
        self.save()?;
        if running {
            Ok(self.snapshot())
        } else {
            self.resume()
        }
    }

    pub fn set_priority(&self, symbols: &Value) {
        let list: Vec<String> = symbols.as_array().map(|a| a.iter().map(|s| super::ui_common::js_trim(&crate::jsutil::js_string(s)).to_uppercase()).collect()).unwrap_or_default();
        *self.priority.lock().unwrap() = list.into_iter().take(600).collect();
    }

    pub async fn repair_missing(self: &Arc<Self>) -> f64 {
        if !self.has_credentials() || self.user_paused() {
            return 0.0;
        }
        let mut reopened = 0.0;
        let tasks: Vec<Task> = self.st.lock().unwrap().tasks.clone();
        for t in tasks {
            let tv = t.lock().unwrap().clone();
            if !is_status(&tv, "done") {
                continue;
            }
            let exists = if let Some(h) = &self.hooks.has_stored {
                match h(Value::Object(tv.clone())).await {
                    Ok(b) => b,
                    Err(_) => continue,
                }
            } else if s_of(&tv, "interval") == "1d" && self.hooks.stored.is_some() {
                match (self.hooks.stored.as_ref().unwrap())(json!({"symbol": tv.get("symbol"), "interval": tv.get("interval")})).await {
                    Ok(r) => r.get("candles").and_then(|c| c.as_array()).is_some_and(|a| !a.is_empty()),
                    Err(_) => continue,
                }
            } else {
                continue;
            };
            if !exists {
                let now = self.now();
                let mut m = t.lock().unwrap();
                for (k, v) in [("status", json!("pending")), ("before", json!(iso(now))), ("pages", json!(0)), ("rows", json!(0)), ("diskPages", json!(0)), ("oldest", Value::Null), ("revision", Value::Null)] {
                    m.insert(k.into(), v);
                }
                reopened += 1.0;
            }
        }
        if reopened > 0.0 {
            let _ = self.save();
        }
        reopened
    }

    pub fn schedule_daily_refresh(self: &Arc<Self>, symbols: &[String]) -> f64 {
        if self.user_paused() || !self.has_credentials() {
            return 0.0;
        }
        let date = ny_date(self.now());
        let missing;
        {
            let mut st = self.st.lock().unwrap();
            let allowed: HashSet<String> = st.tasks.iter().filter(|t| t.lock().unwrap().get("interval").and_then(|v| v.as_str()) == Some("1d")).map(|t| s_of(&t.lock().unwrap(), "symbol")).collect();
            let mut seen = HashSet::new();
            let list: Vec<String> = symbols.iter().filter(|s| seen.insert((*s).clone())).filter(|s| allowed.contains(*s)).cloned().collect();
            if list.is_empty() {
                return 0.0;
            }
            let same_date = st.get("dailyRefreshDate").and_then(|v| v.as_str()) == Some(date.as_str());
            let previous: Vec<(String, Task)> = if same_date { st.daily.clone().unwrap_or_default().into_iter().map(|t| {
                let k = s_of(&t.lock().unwrap(), "symbol");
                (k, t)
            }).collect() } else { vec![] };
            let prev = |s: &str| previous.iter().rev().find(|(k, _)| k == s).map(|(_, t)| t.clone());
            missing = list.iter().filter(|s| prev(s).is_none()).count();
            if missing == 0 {
                return 0.0;
            }
            st.set("dailyRefreshDate", json!(date));
            let d = list.iter().map(|s| prev(s).unwrap_or_else(|| new_task(json!({"symbol": s, "interval": "1d", "refreshOnly": true, "status": "pending", "before": null, "pages": 0, "rows": 0, "revision": null}).as_object().cloned().unwrap()))).collect();
            st.set_daily(d);
        }
        let _ = self.save();
        if !self.running() {
            let _ = self.resume();
        }
        missing as f64
    }

    fn next_task(&self) -> Option<Task> {
        let st = self.st.lock().unwrap();
        if let Some(d) = &st.daily {
            if let Some(t) = d.iter().find(|t| is_status(&t.lock().unwrap(), "pending")) {
                return Some(t.clone());
            }
        }
        let skip = self.skip_minute.lock().unwrap().clone();
        let pending: Vec<Task> = st
            .tasks
            .iter()
            .filter(|t| {
                let m = t.lock().unwrap();
                is_status(&m, "pending") && !(s_of(&m, "interval") == "1m" && skip.as_ref().is_some_and(|f| f(&m)))
            })
            .cloned()
            .collect();
        if pending.is_empty() {
            return None;
        }
        let pages = |t: &Task| f_of(&t.lock().unwrap(), "pages");
        let least = |list: Vec<Task>| -> Option<Task> {
            let mut it = list.into_iter();
            let mut a = it.next()?;
            for b in it {
                if pages(&b) < pages(&a) {
                    a = b;
                }
            }
            Some(a)
        };
        let pri = self.priority.lock().unwrap();
        if !pri.is_empty() {
            let hot: Vec<Task> = pending
                .iter()
                .filter(|t| {
                    let m = t.lock().unwrap();
                    pri.contains(&s_of(&m, "symbol")) && (s_of(&m, "interval") == "1d" || f_of(&m, "pages") < HOT_MINUTE_PAGES)
                })
                .cloned()
                .collect();
            if !hot.is_empty() {
                return least(hot);
            }
        }
        drop(pri);
        if let Some(f) = pending.iter().find(|t| t.lock().unwrap().get("pages").and_then(|v| v.as_f64()) == Some(0.0)) {
            return Some(f.clone());
        }
        let want = {
            let mut c = self.counters.lock().unwrap();
            c.turn += 1.0;
            if c.turn % 2.0 != 0.0 {
                "1m"
            } else {
                "1d"
            }
        };
        least(pending.iter().filter(|t| s_of(&t.lock().unwrap(), "interval") == want).cloned().collect()).or_else(|| least(pending))
    }

    pub fn resume(self: &Arc<Self>) -> Result<Value, String> {
        if self.running() {
            return Ok(self.snapshot());
        }
        if !self.has_credentials() {
            return Err(l("ui.141617d3f713"));
        }
        {
            let mut st = self.st.lock().unwrap();
            if !st.any_pending() && !st.daily_pending() {
                drop(st);
                return Ok(self.snapshot());
            }
            st.set("userPaused", json!(false));
            st.set("status", json!("running"));
            st.set("retryAt", Value::Null);
            st.set("errors", json!([]));
        }
        self.save()?;
        let job = Arc::new(Job { cancel: AtomicBool::new(false) });
        *self.running.lock().unwrap() = Some(job.clone());
        // JS `void this.run(job)` runs synchronously up to its first await: the first task is picked (and, with nothing to
        // do, the job finishes) before resume() returns its snapshot.
        match self.pick(&job) {
            Some(first) => {
                let me = self.clone();
                tokio::spawn(async move { me.run(job, first).await });
            }
            None => {
                if let Err(message) = self.finish(&job) {
                    self.fail(message);
                }
                *self.running.lock().unwrap() = None;
            }
        }
        Ok(self.snapshot())
    }

    pub fn pause(&self, user: bool) -> Value {
        {
            let mut st = self.st.lock().unwrap();
            st.set("userPaused", json!(user));
            if let Some(job) = self.running.lock().unwrap().as_ref() {
                job.cancel.store(true, Ordering::SeqCst);
                st.set("status", json!("stopping"));
            } else if st.any_pending() || st.daily_pending() {
                st.set("status", json!("paused"));
            }
        }
        let _ = self.save();
        self.snapshot()
    }
    pub async fn wait_stopped(&self) {
        while self.running() {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    }

    async fn sleep_loop(&self, job: &Job, delay: f64) {
        let mut elapsed = 0.0;
        while elapsed < delay && !job.cancel.load(Ordering::SeqCst) {
            (self.hooks.sleep)((500.0f64).min(delay - elapsed)).await;
            elapsed += 500.0;
        }
    }

    fn fail(&self, message: String) {
        let mut st = self.st.lock().unwrap();
        st.set("status", json!("error"));
        st.set("userPaused", json!(true));
        st.push_error(json!({"message": message}));
        drop(st);
        let _ = self.save();
    }

    async fn run(self: Arc<Self>, job: Arc<Job>, first: Task) {
        if let Err(message) = self.run_inner(&job, first).await {
            self.fail(message);
        }
        *self.running.lock().unwrap() = None;
    }

    /// top of the loop: next task (None = leave the loop) and the state fields that name it
    fn pick(&self, job: &Job) -> Option<Task> {
        if job.cancel.load(Ordering::SeqCst) {
            return None;
        }
        let t = self.next_task()?;
        let tv = t.lock().unwrap().clone();
        let mut st = self.st.lock().unwrap();
        st.set("symbol", tv.get("symbol").cloned().unwrap_or_else(undef));
        st.set("interval", tv.get("interval").cloned().unwrap_or_else(undef));
        st.set("oldest", tv.get("oldest").cloned().unwrap_or_else(undef));
        st.set("status", json!("running"));
        Some(t)
    }

    async fn run_inner(self: &Arc<Self>, job: &Arc<Job>, first: Task) -> Result<(), String> {
        let mut streak = 0.0f64;
        let mut first = Some(first);
        loop {
            let t = match first.take() {
                Some(t) => t,
                None => match self.pick(job) {
                    Some(t) => t,
                    None => break,
                },
            };
            let tv = t.lock().unwrap().clone();
            let ensure_daily = s_of(&tv, "interval") == "1d" && self.hooks.ensure.is_some();
            if !ensure_daily && !truthy(tv.get("topUp")) && truthy(tv.get("before")) {
                if let Some(stored) = &self.hooks.stored {
                    let s = stored(json!({"symbol": tv.get("symbol"), "interval": tv.get("interval"), "before": tv.get("before")})).await.ok();
                    let tv = t.lock().unwrap().clone();
                    if let Some(first) = stored_page(s.as_ref(), &tv) {
                        let oldest = iso(first);
                        let s = s.unwrap();
                        let now = self.now();
                        {
                            let mut m = t.lock().unwrap();
                            if matches!(m.get("revision"), Some(Value::Null)) && !super::hub_common::is_undef(s.get("revision")) {
                                m.insert("revision".into(), s["revision"].clone());
                            }
                            let pages = to_f(m.get("pages")) + 1.0;
                            let dp = or0(&m, "diskPages") + 1.0;
                            m.insert("before".into(), json!(oldest));
                            m.insert("oldest".into(), json!(oldest));
                            m.insert("pages".into(), num(pages));
                            m.insert("diskPages".into(), num(dp));
                            if s_of(&m, "interval") == "1m" && first < minute_floor(now) {
                                m.insert("status".into(), json!("done"));
                            }
                        }
                        {
                            let mut st = self.st.lock().unwrap();
                            st.set("oldest", json!(oldest));
                            let dp = or0(&st.head, "diskPages") + 1.0;
                            st.set("diskPages", num(dp));
                        }
                        self.save_soon();
                        (self.hooks.sleep)(0.0).await;
                        continue;
                    }
                }
            }
            (self.hooks.sleep)(100.0).await;
            if job.cancel.load(Ordering::SeqCst) {
                break;
            }
            match self.step(job, &t, &mut streak).await {
                Ok(Flow::Next) => continue,
                Ok(Flow::Stop) => break,
                Err(e) => {
                    let status = if e.status.is_finite() { e.status } else { 0.0 };
                    let now = self.now();
                    let tv = t.lock().unwrap().clone();
                    {
                        let mut st = self.st.lock().unwrap();
                        st.push_error(json!({"symbol": tv.get("symbol").cloned().unwrap_or_else(undef), "interval": tv.get("interval").cloned().unwrap_or_else(undef), "message": e.message, "at": num(now)}));
                        let errs = st.get("errors").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                        let n = errs.len();
                        st.set("errors", Value::Array(errs.into_iter().skip(n.saturating_sub(30)).collect()));
                    }
                    if status == 404.0 || status == 400.0 || e.fatal {
                        {
                            let mut m = t.lock().unwrap();
                            m.insert("status".into(), json!("skipped"));
                            m.insert("reason".into(), json!(e.message));
                        }
                        self.save()?;
                        continue;
                    }
                    if e.token_replaced {
                        let tw = {
                            let mut c = self.counters.lock().unwrap();
                            c.token_waits += 1.0;
                            c.token_waits
                        };
                        if tw <= 20.0 {
                            let delay = (300000.0f64).min(15000.0 * 2f64.powf((tw - 1.0).min(4.0)));
                            self.set_waiting(now + delay);
                            self.save()?;
                            self.sleep_loop(job, delay).await;
                            continue;
                        }
                    }
                    let low = e.message.to_lowercase();
                    if status == 401.0 || status == 403.0 || ["저장", "디스크", "save", "disk", "enospc", "eacces", "eperm"].iter().any(|k| low.contains(k)) {
                        {
                            let mut st = self.st.lock().unwrap();
                            st.set("status", json!("error"));
                            st.set("userPaused", json!(true));
                        }
                        self.save()?;
                        break;
                    }
                    streak += 1.0;
                    if streak >= 5.0 {
                        let ar = {
                            let mut c = self.counters.lock().unwrap();
                            c.auto_retries += 1.0;
                            c.auto_retries
                        };
                        if ar > 12.0 {
                            {
                                let mut st = self.st.lock().unwrap();
                                st.set("status", json!("error"));
                                st.set("userPaused", json!(true));
                            }
                            self.save()?;
                            break;
                        }
                        let cool = (1800000.0f64).min(300000.0 * 2f64.powf((ar - 1.0).min(3.0)));
                        streak = 0.0;
                        self.set_waiting(now + cool);
                        self.save()?;
                        self.sleep_loop(job, cool).await;
                        continue;
                    }
                    let delay = (60000.0f64).min(2000.0 * 2f64.powf(streak));
                    self.set_waiting(now + delay);
                    self.save()?;
                    self.sleep_loop(job, delay).await;
                }
            }
        }
        self.finish(job)
    }

    /// after the loop: final status and save
    fn finish(&self, job: &Job) -> Result<(), String> {
        {
            let mut st = self.st.lock().unwrap();
            if st.status() != "error" {
                let partial = st.tasks.iter().any(|t| is_status(&t.lock().unwrap(), "skipped"))
                    || st.daily.as_ref().is_some_and(|d| d.iter().any(|t| is_status(&t.lock().unwrap(), "skipped")))
                    || truthy(st.get("dataIssues"))
                    || truthy(st.get("hadDataIssues"));
                let s = if job.cancel.load(Ordering::SeqCst) {
                    "paused"
                } else if partial {
                    "partial"
                } else {
                    "complete"
                };
                st.set("status", json!(s));
            }
        }
        self.save()
    }

    fn set_waiting(&self, at: f64) {
        let mut st = self.st.lock().unwrap();
        st.set("status", json!("waiting"));
        st.set("retryAt", num(at));
    }
    fn reset_counters(&self, streak: &mut f64) {
        *streak = 0.0;
        let mut c = self.counters.lock().unwrap();
        c.token_waits = 0.0;
        c.auto_retries = 0.0;
        drop(c);
        self.st.lock().unwrap().set("retryAt", Value::Null);
    }

    /// One page (the body of the JS `try`).
    async fn step(self: &Arc<Self>, job: &Arc<Job>, t: &Task, streak: &mut f64) -> Result<Flow, ApiErr> {
        if !self.has_credentials() {
            return Err(ApiErr::status(l("ui.141617d3f713"), 401.0));
        }
        let tv = t.lock().unwrap().clone();
        if s_of(&tv, "interval") == "1d" {
            if let Some(ensure) = &self.hooks.ensure {
                let (me, tt, jj) = (self.clone(), t.clone(), job.clone());
                let opts = EnsureOpts {
                    cancelled: Arc::new(move || jj.cancel.load(Ordering::SeqCst)),
                    on_request: None,
                    on_page: Some(Arc::new(move |rows: f64| {
                        {
                            let mut m = tt.lock().unwrap();
                            let p = to_f(m.get("pages")) + 1.0;
                            let r = to_f(m.get("rows")) + rows;
                            m.insert("pages".into(), num(p));
                            m.insert("rows".into(), num(r));
                        }
                        {
                            let mut st = me.st.lock().unwrap();
                            let p = to_f(st.get("pages")) + 1.0;
                            let r = to_f(st.get("rows")) + rows;
                            st.set("pages", num(p));
                            st.set("rows", num(r));
                        }
                        me.save_soon();
                    })),
                };
                let r = ensure(json!({"symbol": tv.get("symbol"), "interval": "1d", "range": {"from": FULL_FROM}}), opts).await?;
                if job.cancel.load(Ordering::SeqCst) {
                    return Ok(Flow::Stop);
                }
                let tv = t.lock().unwrap().clone();
                let requests = r.get("requests").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                let remaining = r.get("remaining").and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
                if remaining > 0.0 && or0(&tv, "ensureTries") < 2.0 && requests > 0 {
                    t.lock().unwrap().insert("ensureTries".into(), num(or0(&tv, "ensureTries") + 1.0));
                    self.save_soon();
                    return Ok(Flow::Next);
                }
                let now = self.now();
                let oldest = if truthy(r.get("first")) { r["first"].clone() } else { tv.get("oldest").cloned().unwrap_or_else(undef) };
                {
                    let mut m = t.lock().unwrap();
                    m.insert("status".into(), json!("done"));
                    m.insert("topUp".into(), json!(false));
                    m.insert("before".into(), Value::Null);
                    m.insert("oldest".into(), oldest.clone());
                    m.insert("completedAt".into(), num(now));
                    let rem = if super::hub_common::nullish(r.get("remaining")) { Value::Null } else { r["remaining"].clone() };
                    m.insert("ensured".into(), json!({"requests": requests, "added": r.get("added").cloned().unwrap_or_else(undef), "remaining": rem, "at": num(now)}));
                    m.shift_remove("ensureTries");
                }
                {
                    let mut st = self.st.lock().unwrap();
                    if truthy(r.get("reset")) {
                        st.push_error(json!({"symbol": tv.get("symbol").cloned().unwrap_or_else(undef), "message": l("ui.3cfdd9db8ba6")}));
                    }
                    st.set("oldest", oldest);
                }
                self.reset_counters(streak);
                self.save_soon();
                return Ok(Flow::Next);
            }
        }
        let r = (self.hooks.request)(json!({"symbol": tv.get("symbol"), "interval": tv.get("interval"), "count": 200, "before": tv.get("before").cloned().unwrap_or_else(undef), "adjusted": true, "background": true, "requirePersist": true})).await?;
        if truthy(r.get("cacheWriteFailed")) {
            return Err(ApiErr::new(l("ui.8876597e9e63")));
        }
        let bars: Vec<Value> = r.get("candles").and_then(|c| c.as_array()).cloned().unwrap_or_default();
        let tv = t.lock().unwrap().clone();
        let rev_changed = !matches!(tv.get("revision"), Some(Value::Null)) && !super::hub_common::is_undef(r.get("historyRevision")) && !js_eq(r.get("historyRevision"), tv.get("revision"));
        if truthy(r.get("historyReset")) || rev_changed {
            {
                let cutoff = self.st.lock().unwrap().get("cutoff").cloned().unwrap_or_else(undef);
                let mut m = t.lock().unwrap();
                m.insert("before".into(), cutoff);
                m.insert("pages".into(), json!(0));
                m.insert("rows".into(), json!(0));
                m.insert("diskPages".into(), json!(0));
                m.insert("oldest".into(), Value::Null);
                m.insert("revision".into(), r.get("historyRevision").cloned().unwrap_or_else(undef));
                m.shift_remove("jumpRetry");
            }
            self.st.lock().unwrap().push_error(json!({"symbol": tv.get("symbol").cloned().unwrap_or_else(undef), "message": l("ui.3cfdd9db8ba6")}));
            self.save().map_err(ApiErr::new)?;
            return Ok(Flow::Next);
        }
        if !super::hub_common::nullish(r.get("historyRevision")) {
            t.lock().unwrap().insert("revision".into(), r["historyRevision"].clone());
        }
        let mut next = r.get("nextBefore").cloned().unwrap_or_else(undef);
        let before_ms = parse_v(tv.get("before"));
        if !bars.is_empty() && truthy(Some(&next)) {
            let n = parse_v(Some(&next));
            if !n.is_finite() || n >= before_ms {
                return Err(ApiErr::fatal(l("ui.cfba20cf9fc4")));
            }
        }
        let dated: Vec<&Value> = bars.iter().filter(|c| parse_v(c.get("timestamp")).is_finite()).collect();
        let gap = max_gap(&s_of(&tv, "interval"));
        if !truthy(tv.get("topUp")) && !truthy(tv.get("refreshOnly")) && !dated.is_empty() {
            let ts = |c: &Value| c["timestamp"].clone();
            let mut earliest = ts(dated[0]);
            let mut latest = ts(dated[0]);
            for c in &dated {
                if parse_v(c.get("timestamp")) < parse_v(Some(&earliest)) {
                    earliest = ts(c);
                }
                if parse_v(c.get("timestamp")) > parse_v(Some(&latest)) {
                    latest = ts(c);
                }
            }
            let cutoff = self.st.lock().unwrap().get("cutoff").cloned();
            if !js_eq(tv.get("before"), cutoff.as_ref()) && before_ms - parse_v(Some(&latest)) > gap {
                if !js_eq(tv.get("jumpRetry"), tv.get("before")) {
                    t.lock().unwrap().insert("jumpRetry".into(), tv.get("before").cloned().unwrap_or_else(undef));
                    self.save_soon();
                    return Ok(Flow::Next);
                }
                let mut gaps = tv.get("gaps").and_then(|g| g.as_array()).cloned().unwrap_or_default();
                gaps.push(json!([iso(parse_v(Some(&latest))), iso(before_ms)]));
                let n = gaps.len();
                t.lock().unwrap().insert("gaps".into(), Value::Array(gaps.into_iter().skip(n.saturating_sub(20)).collect()));
            }
            if truthy(Some(&next)) && parse_v(Some(&earliest)) - parse_v(Some(&next)) > gap {
                if parse_v(Some(&earliest)) >= before_ms {
                    return Err(ApiErr::fatal(l("ui.cfba20cf9fc4")));
                }
                next = earliest.clone();
                let mut m = t.lock().unwrap();
                let cj = or0(&m, "cursorJumps") + 1.0;
                m.insert("cursorJumps".into(), num(cj));
            }
        }
        t.lock().unwrap().shift_remove("jumpRetry");
        if truthy(r.get("dataIssues")) {
            let add = to_f(if super::hub_common::nullish(r.get("newDataIssues")) { r.get("dataIssues") } else { r.get("newDataIssues") });
            {
                let mut st = self.st.lock().unwrap();
                st.set("hadDataIssues", json!(true));
                let d = or0(&st.head, "dataIssues") + add;
                st.set("dataIssues", num(d));
            }
            let mut m = t.lock().unwrap();
            let d = or0(&m, "dataIssues") + add;
            m.insert("dataIssues".into(), num(d));
        }
        let now = self.now();
        {
            let mut m = t.lock().unwrap();
            let p = to_f(m.get("pages")) + 1.0;
            let rw = to_f(m.get("rows")) + bars.len() as f64;
            m.insert("pages".into(), num(p));
            m.insert("rows".into(), num(rw));
        }
        {
            let mut st = self.st.lock().unwrap();
            let p = to_f(st.get("pages")) + 1.0;
            let rw = to_f(st.get("rows")) + bars.len() as f64;
            st.set("pages", num(p));
            st.set("rows", num(rw));
        }
        let oldest = if dated.is_empty() {
            t.lock().unwrap().get("oldest").cloned().unwrap_or_else(undef)
        } else {
            let mut old = dated[0]["timestamp"].clone();
            for c in &dated {
                if parse_v(c.get("timestamp")) < parse_v(Some(&old)) {
                    old = c["timestamp"].clone();
                }
            }
            old
        };
        {
            let mut m = t.lock().unwrap();
            m.insert("oldest".into(), oldest.clone());
            self.st.lock().unwrap().set("oldest", oldest.clone());
            if truthy(m.get("refreshOnly")) {
                m.insert("status".into(), json!("done"));
                m.insert("completedAt".into(), num(now));
            } else if truthy(m.get("topUp")) {
                m.insert("topUp".into(), json!(false));
                m.insert("status".into(), json!("done"));
            } else if bars.is_empty() || !truthy(Some(&next)) || (s_of(&m, "interval") == "1m" && truthy(Some(&oldest)) && parse_v(Some(&oldest)) < minute_floor(now)) {
                m.insert("status".into(), json!("done"));
            } else {
                m.insert("before".into(), json!(crate::jsutil::js_string(&next)));
            }
        }
        self.reset_counters(streak);
        self.save_soon();
        Ok(Flow::Next)
    }

    /// Daily top-up: about once a day every finished daily task fetches its newest page again.
    pub fn top_up_daily(self: &Arc<Self>) -> Result<f64, String> {
        let now = self.now();
        if !self.has_credentials() || now - super::hub_common::num_or0(self.st.lock().unwrap().get("dailyTopUpAt")) < 18.0 * 3600000.0 {
            return Ok(0.0);
        }
        let mut n = 0.0;
        let running = self.running();
        {
            let mut st = self.st.lock().unwrap();
            for t in &st.tasks {
                let mut m = t.lock().unwrap();
                if s_of(&m, "interval") == "1d" && is_status(&m, "done") {
                    m.insert("status".into(), json!("pending"));
                    m.insert("topUp".into(), json!(true));
                    m.insert("before".into(), Value::Null);
                    n += 1.0;
                }
            }
            st.set("dailyTopUpAt", num(now));
            if n > 0.0 && !running {
                st.set("status", json!("paused"));
            }
        }
        self.save()?;
        if n > 0.0 && !self.running() && !self.user_paused() && self.has_credentials() {
            self.resume()?;
        }
        Ok(n)
    }

    pub fn invalidate(self: &Arc<Self>, symbol: &str, interval: &str, revision: Value, auto_resume: bool) {
        {
            let mut st = self.st.lock().unwrap();
            let tasks: Vec<Task> = st.tasks.iter().filter(|t| {
                let m = t.lock().unwrap();
                s_of(&m, "symbol") == symbol && s_of(&m, "interval") == interval
            }).cloned().collect();
            if tasks.is_empty() {
                return;
            }
            let cutoff = st.get("cutoff").cloned().unwrap_or_else(undef);
            for t in tasks {
                let mut m = t.lock().unwrap();
                for (k, v) in [("status", json!("pending")), ("before", cutoff.clone()), ("pages", json!(0)), ("rows", json!(0)), ("diskPages", json!(0)), ("oldest", Value::Null), ("revision", revision.clone())] {
                    m.insert(k.into(), v);
                }
            }
            if !self.running() {
                let s = if st.user_paused() { "paused" } else { "interrupted" };
                st.set("status", json!(s));
            }
        }
        let _ = self.save();
        if auto_resume && !self.running() && !self.user_paused() && self.has_credentials() {
            let _ = self.resume();
        }
    }

    pub fn reset(&self) -> Result<Value, String> {
        if self.running() {
            return Err(l("ui.93658c148fd5"));
        }
        *self.st.lock().unwrap() = St::fresh(json!({"version": 1, "status": "idle", "userPaused": true, "tasks": null, "pages": 0, "rows": 0, "errors": []}));
        self.save()?;
        Ok(self.snapshot())
    }
}

/// `t.interval` as JS string concatenation prints it
fn interval_js(t: &Map<String, Value>) -> String {
    match t.get("interval") {
        None => "undefined".into(),
        Some(v) if crate::ipc::is_undef(v) => "undefined".into(),
        Some(v) => crate::jsutil::js_string(v),
    }
}
/// `x + 1` for a numeric field (undefined -> NaN)
fn to_f(v: Option<&Value>) -> f64 {
    super::hub_common::to_num(v)
}

#[allow(dead_code)]
fn _unused(m: &mut Map<String, Value>) {
    set_undef(m, "x");
    let _ = parse_date("");
}
