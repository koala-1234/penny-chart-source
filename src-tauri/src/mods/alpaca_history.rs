//! Port of the JS part of `alpaca-history.cjs` (drop-in `rust-host/proxy/alpaca-history.cjs`): Alpaca credentials (safeStorage =
//! DPAPI as the sidecar did, `market_common::secure`), the paced request queue (320 ms, foreground first), daily candles,
//! on-demand chart reads, range downloads, and the 15-minute backfill job (`alpaca-backfill.json`: back / deep / forward phases,
//! repairGaps, retries). The HTTP call, bar mappings, coverage and the next() choice: `penny_core::alpaca_history`.
//! Tasks are shared objects (`Arc<Mutex<Map>>`) like the JS task references held across awaits.
//! `fetchImpl` injection (JS tests only) is not ported: requests go through `penny_core::http` (PENNY_HTTP_REPLAY in tests).
use super::hub_common::{iso, num, parse_date, parse_v, strip_undef, truthy, ApiErr, BoxFut, CandleStore};
use super::main_locale::l;
use super::market_common::secure;
use penny_core::alpaca_history as core;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const PAGE: f64 = 10000.0;
const GAP_MS: f64 = 320.0;
const FRESH_MS: f64 = 16.0 * 60000.0;
const MINUTE_RETAIN_MONTHS: i64 = 6;
const INTRADAY_KEEP_MONTHS: f64 = 24.0;

pub type OnBars = Arc<dyn Fn(Vec<Value>) -> BoxFut<Result<(), ApiErr>> + Send + Sync>;
type Task = Arc<Mutex<Map<String, Value>>>;

/// `/^[A-Z][A-Z0-9.\-]{0,9}$/` and not an index
pub fn is_us(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 10 && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-') && s != "KOSPI" && s != "KOSDAQ"
}
fn minute_start(now: f64) -> String {
    let (y, m, _) = super::hub_common::civil_from_days((now / 86400000.0).floor() as i64);
    let total = y * 12 + (m - 1) - MINUTE_RETAIN_MONTHS;
    iso(super::hub_common::days_from_civil(total.div_euclid(12), total.rem_euclid(12) + 1, 1) as f64 * 86400000.0)
}
/// months 'YYYY-MM' from `from` to `to` inclusive
fn months_between(from: &str, to: &str) -> Vec<String> {
    let ym = |s: &str| -> Option<(i64, i64)> { Some((s.get(0..4)?.parse().ok()?, s.get(5..7)?.parse().ok()?)) };
    let (Some((mut y, mut m)), Some((ty, tm))) = (ym(from), ym(to)) else { return vec![] };
    let mut out = vec![];
    while (y, m) <= (ty, tm) {
        out.push(format!("{y:04}-{m:02}"));
        m += 1;
        if m > 12 {
            m = 1;
            y += 1;
        }
        if out.len() > 2400 {
            break;
        }
    }
    out
}
fn s_of(m: &Map<String, Value>, k: &str) -> String {
    m.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string()
}
fn status(m: &Map<String, Value>, k: &str) -> String {
    s_of(m, k)
}

struct Req {
    key: String,
    secret: String,
    symbol: String,
    params: Map<String, Value>,
    priority: f64,
    tx: tokio::sync::oneshot::Sender<Result<Value, ApiErr>>,
}

struct St {
    head: Map<String, Value>,
    tasks: Vec<Task>,
}
impl St {
    fn to_value(&self) -> Value {
        let mut out = Map::new();
        for (k, v) in &self.head {
            out.insert(k.clone(), if k == "tasks" { Value::Array(self.tasks.iter().map(|t| Value::Object(t.lock().unwrap().clone())).collect()) } else { v.clone() });
        }
        Value::Object(out)
    }
    fn set(&mut self, k: &str, v: Value) {
        self.head.insert(k.into(), v);
    }
    fn inc(&mut self, k: &str, by: f64) {
        let v = super::hub_common::to_num(self.head.get(k)) + by;
        self.head.insert(k.into(), num(v));
    }
    fn push_error(&mut self, e: Value, keep: usize) {
        let mut errs = self.head.get("errors").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        errs.push(e);
        let n = errs.len();
        self.head.insert("errors".into(), Value::Array(errs.into_iter().skip(n.saturating_sub(keep)).collect()));
    }
}

pub struct AlpacaHistory {
    pub dir: PathBuf,
    store: Arc<dyn CandleStore>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
    config_file: PathBuf,
    state_file: PathBuf,
    st: Mutex<St>,
    running: Mutex<Option<Arc<AtomicBool>>>,
    priority: Mutex<HashSet<String>>,
    last_request: Mutex<f64>,
    requests: Mutex<Vec<Req>>,
    pumping: AtomicBool,
    save_timer: AtomicBool,
    counters: Mutex<(f64, f64)>,
    repaired_at: Mutex<f64>,
    /// set by toss-backend from the storage level (`alpaca.depthMonths`)
    pub depth_months: Mutex<Option<f64>>,
}

impl AlpacaHistory {
    pub fn new(dir: PathBuf, store: Arc<dyn CandleStore>, now: Arc<dyn Fn() -> f64 + Send + Sync>, sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>) -> Arc<AlpacaHistory> {
        let config_file = dir.join("alpaca.json");
        let state_file = dir.join("alpaca-backfill.json");
        let mut head = json!({"version": 1, "status": "idle", "tasks": null, "rows": 0, "pages": 0, "errors": [], "depthYears": 2}).as_object().cloned().unwrap();
        let mut tasks: Vec<Task> = vec![];
        if let Some(Value::Object(s)) = std::fs::read_to_string(&state_file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            if s.get("version").and_then(|v| v.as_f64()) == Some(1.0) && s.get("tasks").is_some_and(|t| t.is_array()) {
                head = Map::new();
                for (k, v) in s {
                    if k == "tasks" {
                        tasks = v.as_array().unwrap().iter().map(|t| Arc::new(Mutex::new(t.as_object().cloned().unwrap_or_default()))).collect();
                        head.insert(k, Value::Null);
                    } else {
                        head.insert(k, v);
                    }
                }
            }
        }
        let mut st = St { head, tasks };
        let hv = |st: &St, k: &str| st.head.get(k).and_then(|v| v.as_f64());
        if hv(&st, "paginationVersion") != Some(1.0) {
            for t in &st.tasks {
                let mut t = t.lock().unwrap();
                let before = parse_v(t.get("before"));
                let start = parse_v(t.get("start"));
                if status(&t, "status") == "done" && (!truthy(t.get("before")) || !truthy(t.get("start")) || before > start) {
                    t.insert("status".into(), json!("pending"));
                }
                if status(&t, "status") != "skipped" && status(&t, "deepStatus") == "done" && (!truthy(t.get("deepBefore")) || !truthy(t.get("deepStart")) || parse_v(t.get("deepBefore")) > parse_v(t.get("deepStart"))) {
                    t.insert("deepStatus".into(), json!("pending"));
                }
            }
            st.set("paginationVersion", json!(1));
        }
        let reopen_deep = |st: &St| {
            for t in &st.tasks {
                let mut t = t.lock().unwrap();
                if status(&t, "status") != "skipped" {
                    t.insert("deepStatus".into(), json!("pending"));
                    t.insert("deepBefore".into(), Value::Null);
                    t.insert("deepRows".into(), json!(0));
                    if let Some(Value::Object(p)) = t.get_mut("pagination") {
                        p.shift_remove("deep");
                    }
                }
            }
        };
        if hv(&st, "summaryMinutes") != Some(15.0) {
            reopen_deep(&st);
            st.set("summaryMinutes", json!(15));
        }
        let tier = hv(&st, "historyTierVersion");
        if tier != Some(1.0) && tier != Some(2.0) {
            for t in &st.tasks {
                let mut t = t.lock().unwrap();
                if status(&t, "status") != "skipped" {
                    for (k, v) in [("status", json!("pending")), ("before", Value::Null), ("deepStatus", json!("pending")), ("deepBefore", Value::Null), ("forwardAt", json!(0))] {
                        t.insert(k.into(), v);
                    }
                    t.shift_remove("pagination");
                }
            }
            st.set("historyTierVersion", json!(1));
        }
        if hv(&st, "historyTierVersion") == Some(1.0) {
            reopen_deep(&st);
            st.set("historyTierVersion", json!(2));
        }
        if matches!(st.head.get("status").and_then(|v| v.as_str()), Some("running" | "waiting" | "stopping" | "watching")) {
            st.set("status", json!("interrupted"));
        }
        Arc::new(AlpacaHistory { dir, store, now, sleep, config_file, state_file, st: Mutex::new(st), running: Mutex::new(None), priority: Mutex::new(HashSet::new()), last_request: Mutex::new(0.0), requests: Mutex::new(vec![]), pumping: AtomicBool::new(false), save_timer: AtomicBool::new(false), counters: Mutex::new((0.0, 0.0)), repaired_at: Mutex::new(0.0), depth_months: Mutex::new(None) })
    }
    fn now(&self) -> f64 {
        (self.now)()
    }
    // ---- credentials ----
    fn config(&self) -> Value {
        penny_core::user_json::read(&self.config_file).unwrap_or(json!({}))
    }
    pub fn credentials(&self) -> Option<(String, String)> {
        let c = self.config();
        if (!truthy(c.get("keyId")) && !truthy(c.get("keyIdEncrypted"))) || !truthy(c.get("secret")) {
            return None;
        }
        let key = if truthy(c.get("keyIdEncrypted")) {
            let k = secure::decrypt(c["keyIdEncrypted"].as_str().unwrap_or(""));
            if k.is_empty() {
                return None;
            }
            k
        } else {
            crate::jsutil::js_string(&c["keyId"])
        };
        let secret = secure::decrypt(c["secret"].as_str().unwrap_or(""));
        if secret.is_empty() {
            return None;
        }
        Some((key, secret))
    }
    pub fn configured(&self) -> bool {
        self.credentials().is_some()
    }
    pub fn depth_years(&self) -> f64 {
        let m = self.depth_months.lock().unwrap().filter(|m| *m != 0.0 && !m.is_nan()).unwrap_or(INTRADAY_KEEP_MONTHS);
        m / 12.0
    }
    pub fn public_config(&self) -> Map<String, Value> {
        let key = self.credentials().map(|c| c.0);
        let masked = match key.filter(|k| !k.is_empty()) {
            Some(k) => {
                let u: Vec<u16> = k.encode_utf16().collect();
                let head = String::from_utf16_lossy(&u[..u.len().min(4)]);
                let tail = String::from_utf16_lossy(&u[u.len().saturating_sub(3)..]);
                format!("{head}…{tail}")
            }
            None => String::new(),
        };
        json!({"configured": self.configured(), "keyId": masked, "depthYears": num(self.depth_years())}).as_object().cloned().unwrap()
    }
    async fn test(&self, key: &str, secret: &str) -> Result<bool, ApiErr> {
        let end = iso(self.now() - 20.0 * 60000.0);
        let start = iso(self.now() - 14.0 * 86400000.0);
        let r = self.request(key, secret, "AAPL", json!({"timeframe": "1Day", "start": start, "end": end, "limit": "10"}), false).await?;
        if !r.get("bars").and_then(|b| b.as_array()).is_some_and(|a| !a.is_empty()) {
            return Err(ApiErr::new(l("ui.329c0585df15")));
        }
        Ok(true)
    }
    /// save({keyId, secret, depthYears})
    pub async fn save(&self, req: &Value) -> Result<Value, ApiErr> {
        let old = self.config();
        let cur = self.credentials();
        let key_in = if truthy(req.get("keyId")) { crate::jsutil::js_string(&req["keyId"]) } else { cur.as_ref().map(|c| c.0.clone()).unwrap_or_default() };
        let key = super::ui_common::js_trim(&key_in).to_string();
        let sec_in = if truthy(req.get("secret")) { crate::jsutil::js_string(&req["secret"]) } else { String::new() };
        let sec_t = super::ui_common::js_trim(&sec_in).to_string();
        let secret = if !sec_t.is_empty() { sec_t } else { cur.map(|c| c.1).unwrap_or_default() };
        if key.is_empty() || secret.is_empty() {
            return Err(ApiErr::new(l("ui.dcc0a5b329ff")));
        }
        self.test(&key, &secret).await?;
        if !secure::available() {
            return Err(ApiErr::new(l("ui.b57ab2c0effb")));
        }
        let d = super::hub_common::to_num(req.get("depthYears"));
        let depth = if [1.0, 2.0, 3.0, 5.0, 10.0].contains(&d) { num(d) } else if truthy(old.get("depthYears")) { old["depthYears"].clone() } else { json!(2) };
        let body = json!({"keyIdEncrypted": secure::encrypt(&key).map_err(ApiErr::new)?, "secret": secure::encrypt(&secret).map_err(ApiErr::new)?, "depthYears": depth});
        super::market_common::write_replace(&self.config_file, body.to_string().as_bytes()).map_err(ApiErr::new)?;
        Ok(Value::Object(self.public_config()))
    }
    pub async fn remove(&self) -> Value {
        self.pause(false);
        self.wait_stopped().await;
        let _ = std::fs::remove_file(&self.config_file);
        Value::Object(self.public_config())
    }
    // ---- HTTP: one paced queue, foreground first ----
    pub async fn request(&self, key: &str, secret: &str, symbol: &str, params: Value, foreground: bool) -> Result<Value, ApiErr> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.requests.lock().unwrap().push(Req { key: key.into(), secret: secret.into(), symbol: symbol.into(), params: params.as_object().cloned().unwrap_or_default(), priority: if foreground { 1.0 } else { 0.0 }, tx });
        self.drain_requests().await;
        rx.await.unwrap_or_else(|_| Err(ApiErr::new("request dropped")))
    }
    /// JS drainRequests: the first caller pumps the whole queue; later callers wait on their own answer
    async fn drain_requests(&self) {
        if self.pumping.swap(true, Ordering::SeqCst) {
            return;
        }
        loop {
            let job = {
                let mut q = self.requests.lock().unwrap();
                if q.is_empty() {
                    self.pumping.store(false, Ordering::SeqCst);
                    break;
                }
                let mut best = 0;
                for (i, j) in q.iter().enumerate() {
                    if j.priority > q[best].priority {
                        best = i;
                    }
                }
                q.remove(best)
            };
            let r = self.request_now(&job.key, &job.secret, &job.symbol, &job.params).await;
            let _ = job.tx.send(r);
        }
    }
    async fn request_now(&self, key: &str, secret: &str, symbol: &str, params: &Map<String, Value>) -> Result<Value, ApiErr> {
        let wait = *self.last_request.lock().unwrap() + GAP_MS - self.now();
        if wait > 0.0 {
            (self.sleep)(wait).await;
        }
        *self.last_request.lock().unwrap() = self.now();
        let r = core::request(key, secret, symbol, params, 30000).await.map_err(|e| ApiErr::new(e.to_string()))?;
        if !(200..=299).contains(&r.status) {
            let msg = if truthy(r.json.get("message")) { crate::jsutil::js_string(&r.json["message"]) } else { format!("{}{}", l("ui.3190f892abf2"), r.status) };
            return Err(ApiErr::status(msg, r.status as f64));
        }
        Ok(r.json)
    }
    /// dailyCandles(symbol, {period1, period2, count, adjusted, foreground, cancelled})
    pub async fn daily_candles(&self, symbol: &str, o: &Value, cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>) -> Result<Value, ApiErr> {
        let Some((key, secret)) = self.credentials() else { return Err(ApiErr::new(l("ui.294b980ff9df"))) };
        let p1 = o.get("period1").filter(|v| !v.is_null() && !crate::ipc::is_undef(v));
        let p2 = o.get("period2").filter(|v| !v.is_null() && !crate::ipc::is_undef(v));
        let start = match p1 {
            None => "2016-01-01T00:00:00Z".to_string(),
            Some(v) => iso(super::hub_common::to_num(Some(v)) * 1000.0),
        };
        let end = iso((match p2 {
            None => f64::INFINITY,
            Some(v) => super::hub_common::to_num(Some(v)) * 1000.0,
        })
        .min(self.now() - FRESH_MS));
        if start > end {
            return Ok(json!([]));
        }
        let count = o.get("count").map(|v| super::hub_common::to_num(Some(v))).filter(|c| *c != 0.0 && !c.is_nan());
        let adjusted = o.get("adjusted").map(|v| truthy(Some(v)) || crate::ipc::is_undef(v)).unwrap_or(true);
        let foreground = truthy(o.get("foreground"));
        let mut rows: Vec<Value> = vec![];
        let mut seen = HashSet::new();
        let mut token: Option<String> = None;
        loop {
            if cancelled.as_ref().is_some_and(|c| c()) {
                break;
            }
            let limit = match count {
                Some(c) => (PAGE).min(c - rows.len() as f64),
                None => PAGE,
            };
            let mut params = json!({"timeframe": "1Day", "start": start, "end": end, "sort": if count.is_some() { "desc" } else { "asc" }, "adjustment": if adjusted { "all" } else { "raw" }, "limit": crate::jsutil::js_num(limit)});
            if let Some(t) = &token {
                params["page_token"] = json!(t);
            }
            let r = self.request(&key, &secret, symbol, params, foreground).await?;
            if let Some(b) = r.get("bars").filter(|b| b.as_array().is_some_and(|a| !a.is_empty())) {
                if let Value::Array(a) = core::daily_rows(b) {
                    rows.extend(a);
                }
            }
            token = r.get("next_page_token").filter(|v| truthy(Some(v))).map(crate::jsutil::js_string);
            if let Some(t) = &token {
                if !seen.insert(t.clone()) {
                    return Err(ApiErr::new(l("ui.308741f09b93")));
                }
            }
            if token.is_none() || count.is_some_and(|c| rows.len() as f64 >= c) {
                break;
            }
        }
        rows.sort_by(|a, b| parse_v(a.get("timestamp")).partial_cmp(&parse_v(b.get("timestamp"))).unwrap_or(std::cmp::Ordering::Equal));
        Ok(Value::Array(rows))
    }
    /// readRemote({symbol, interval, before, limit, sessionMode})
    pub async fn read_remote(&self, req: &Value) -> Result<Value, ApiErr> {
        let Some((key, secret)) = self.credentials() else { return Err(ApiErr::new(l("ui.294b980ff9df"))) };
        let symbol = crate::jsutil::js_string(&req["symbol"]);
        let interval = req.get("interval").and_then(|v| v.as_str()).unwrap_or("1m");
        let seconds = match interval {
            "1m" => 60.0,
            "3m" => 180.0,
            "5m" => 300.0,
            "15m" => 900.0,
            "30m" => 1800.0,
            "1h" => 3600.0,
            "2h" => 7200.0,
            "4h" => 14400.0,
            _ => 60.0,
        };
        let regular = req.get("sessionMode").and_then(|v| v.as_str()) == Some("regular");
        let base = if seconds < 900.0 { 60.0 } else if seconds < 3600.0 || regular { 900.0 } else { 3600.0 };
        let timeframe = if base == 60.0 { "1Min" } else if base == 900.0 { "15Min" } else { "1Hour" };
        let edge = self.now() - FRESH_MS;
        let before = match req.get("before") {
            None => f64::INFINITY,
            Some(v) if crate::ipc::is_undef(v) => f64::INFINITY,
            Some(v) => super::hub_common::to_num(Some(v)),
        };
        let anchor = if before.is_finite() { before * 1000.0 - 1000.0 } else { edge };
        let end = iso(anchor.min(edge));
        let limit = match req.get("limit") {
            None => 200.0,
            Some(v) if crate::ipc::is_undef(v) => 200.0,
            Some(v) => super::hub_common::to_num(Some(v)),
        };
        let want = (20000.0f64).min(((1.0f64).max((5000.0f64).min(limit)) * seconds / base * if regular { 5.0 } else { 1.0 }).ceil() + 32.0);
        let mut bars: Vec<Value> = vec![];
        let mut token: Option<String> = None;
        for _ in 0..4 {
            let mut params = json!({"timeframe": timeframe, "start": "2016-01-01T00:00:00Z", "end": end, "sort": "desc", "limit": crate::jsutil::js_num((PAGE).min(want - bars.len() as f64))});
            if let Some(t) = &token {
                params["page_token"] = json!(t);
            }
            let r = self.request(&key, &secret, &symbol, params, true).await?;
            bars.extend(r.get("bars").and_then(|b| b.as_array()).cloned().unwrap_or_default());
            let next = r.get("next_page_token").filter(|v| truthy(Some(v))).map(crate::jsutil::js_string);
            if next.is_some() && next == token {
                return Err(ApiErr::new(l("ui.b3c5abc8c6f8")));
            }
            token = next;
            if token.is_none() || bars.len() as f64 >= want {
                break;
            }
        }
        let chart = core::chart_bars(&Value::Array(bars)).map_err(|e| ApiErr::new(e.to_string()))?;
        Ok(json!({"bars": chart, "source": "alpaca", "baseSeconds": num(base), "temporary": true, "hasMore": token.is_some()}))
    }
    /// fetchRange(symbol, timeframe, from, to, onBars, isCancelled) -> rows
    pub async fn fetch_range(&self, symbol: &str, timeframe: &str, from: &str, to: &str, on_bars: OnBars, cancelled: Arc<dyn Fn() -> bool + Send + Sync>) -> Result<f64, ApiErr> {
        let Some((key, secret)) = self.credentials() else { return Err(ApiErr::new(l("ui.3cd8009dc100"))) };
        let end = iso(parse_date(to).min(self.now() - FRESH_MS));
        let start = super::hub_common::iso_opt(parse_date(from)).ok_or_else(|| ApiErr::new("Invalid time value"))?;
        if parse_date(&start) >= parse_date(&end) {
            return Ok(0.0);
        }
        let mut rows = 0.0;
        let mut token: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            if cancelled() {
                break;
            }
            let mut params = json!({"timeframe": timeframe, "start": start, "end": end, "limit": crate::jsutil::js_num(PAGE), "sort": "asc"});
            if let Some(t) = &token {
                params["page_token"] = json!(t);
            }
            let r = self.request(&key, &secret, symbol, params, false).await?;
            let bars = r.get("bars").and_then(|b| b.as_array()).cloned().unwrap_or_default();
            let next = r.get("next_page_token").filter(|v| truthy(Some(v))).map(crate::jsutil::js_string);
            if let Some(n) = &next {
                if seen.contains(n) {
                    return Err(ApiErr::new(l("ui.308741f09b93")));
                }
            }
            if !bars.is_empty() {
                let n = bars.len() as f64;
                on_bars(bars).await?;
                rows += n;
            }
            token = next;
            match &token {
                Some(t) => {
                    seen.insert(t.clone());
                }
                None => break,
            }
        }
        Ok(rows)
    }
    pub fn to_candles(&self, bars: &Value) -> Value {
        core::to_candles(bars).unwrap_or(json!([]))
    }

    // ---- backfill job ----
    pub fn save_now(&self) -> Result<(), String> {
        let text = serde_json::to_string(&strip_undef(&self.st.lock().unwrap().to_value())).map_err(|e| e.to_string())?;
        super::hub_common::write_atomic(&self.state_file, &text, false).map_err(|e| e.to_string())
    }
    fn save_soon(self: &Arc<Self>) {
        if self.save_timer.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
            me.save_timer.store(false, Ordering::SeqCst);
            let _ = me.save_now();
        });
    }
    pub fn set_priority(&self, symbols: &Value) {
        let list: Vec<String> = symbols.as_array().map(|a| a.iter().map(|s| crate::jsutil::js_string(s).to_uppercase()).filter(|s| is_us(s)).take(300).collect()).unwrap_or_default();
        *self.priority.lock().unwrap() = list.into_iter().collect();
    }
    /// update(symbols): keep cursors, reopen finished symbols when the target is deeper
    pub fn update(self: &Arc<Self>, symbols: &[String]) -> Value {
        let now = self.now();
        let depth = self.depth_years();
        let deep_start = format!("{}T00:00:00Z", &iso(now - depth * 365.25 * 86400000.0)[..10]);
        let start = minute_start(now);
        {
            let mut st = self.st.lock().unwrap();
            let keep: Vec<(String, Task)> = st.tasks.iter().map(|t| (s_of(&t.lock().unwrap(), "symbol"), t.clone())).collect();
            let mut seen = HashSet::new();
            let list: Vec<String> = symbols.iter().map(|s| s.to_uppercase()).filter(|s| is_us(s)).filter(|s| seen.insert(s.clone())).collect();
            let mut tasks = vec![];
            for symbol in list {
                let t = keep.iter().rev().find(|(k, _)| *k == symbol).map(|(_, t)| t.lock().unwrap().clone()).unwrap_or_else(|| json!({"symbol": symbol, "before": null, "status": "pending", "pages": 0, "rows": 0, "oldest": null}).as_object().cloned().unwrap());
                // JS mutates the kept object, then the task list gets a copy `{...t, start, deepStart}`
                let mut t = t;
                if status(&t, "status") == "done" && truthy(t.get("start")) && parse_date(&start) < parse_v(t.get("start")) {
                    t.insert("status".into(), json!("pending"));
                    if let Some(Value::Object(p)) = t.get_mut("pagination") {
                        p.shift_remove("back");
                    }
                }
                if !truthy(t.get("deepStatus")) || (status(&t, "deepStatus") == "done" && truthy(t.get("deepStart")) && parse_date(&deep_start) < parse_v(t.get("deepStart"))) {
                    t.insert("deepStatus".into(), json!("pending"));
                    let db = if truthy(t.get("deepBefore")) {
                        t["deepBefore"].clone()
                    } else if truthy(t.get("oldest")) && s_of(&t, "oldest") < start {
                        t["oldest"].clone()
                    } else {
                        Value::Null
                    };
                    t.insert("deepBefore".into(), db);
                }
                if t.get("pagination").and_then(|p| p.get("deep")).is_some_and(|d| truthy(Some(d))) && truthy(t.get("deepStart")) && parse_date(&deep_start) - parse_v(t.get("deepStart")) > 31.0 * 86400000.0 {
                    if let Some(Value::Object(p)) = t.get_mut("pagination") {
                        p.shift_remove("deep");
                    }
                }
                // the kept object itself was mutated in JS too (a running step may still hold it)
                if let Some((_, orig)) = keep.iter().rev().find(|(k, _)| *k == symbol) {
                    *orig.lock().unwrap() = t.clone();
                }
                t.insert("start".into(), json!(start));
                t.insert("deepStart".into(), json!(deep_start));
                tasks.push(Arc::new(Mutex::new(t)));
            }
            st.tasks = tasks;
            st.set("depthYears", num(depth));
            if !self.running() {
                let pending = st.tasks.iter().any(|t| {
                    let t = t.lock().unwrap();
                    status(&t, "status") == "pending" || status(&t, "deepStatus") == "pending"
                });
                st.set("status", json!(if pending { "paused" } else { "complete" }));
            }
        }
        let _ = self.save_now();
        if self.configured() {
            self.resume()
        } else {
            self.snapshot()
        }
    }
    pub fn coverage(&self) -> f64 {
        let tasks: Vec<Value> = self.st.lock().unwrap().tasks.iter().map(|t| Value::Object(t.lock().unwrap().clone())).collect();
        core::coverage(&tasks, self.now())
    }
    pub fn running(&self) -> bool {
        self.running.lock().unwrap().is_some()
    }
    pub fn user_paused(&self) -> bool {
        truthy(self.st.lock().unwrap().head.get("userPaused"))
    }
    pub fn set_user_paused(&self, v: bool) {
        self.st.lock().unwrap().set("userPaused", json!(v));
    }
    pub fn status(&self) -> String {
        self.st.lock().unwrap().head.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string()
    }
    pub fn task_symbols(&self) -> Vec<String> {
        self.st.lock().unwrap().tasks.iter().map(|t| s_of(&t.lock().unwrap(), "symbol")).collect()
    }
    pub fn state_value(&self) -> Value {
        self.st.lock().unwrap().to_value()
    }
    pub fn snapshot(&self) -> Value {
        let cov = self.coverage();
        let st = self.st.lock().unwrap();
        let tasks: Vec<Map<String, Value>> = st.tasks.iter().map(|t| t.lock().unwrap().clone()).collect();
        let g = |k: &str| st.head.get(k).cloned().unwrap_or_else(crate::ipc::undef);
        let errs = st.head.get("errors").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        let n = errs.len();
        let mut out = json!({
            "status": g("status"), "percent": num(cov), "total": tasks.len(),
            "completed": tasks.iter().filter(|t| status(t, "status") == "done" && status(t, "deepStatus") == "done").count(),
            "skipped": tasks.iter().filter(|t| status(t, "status") == "skipped").count(),
            "started": tasks.iter().filter(|t| t.get("pages").and_then(|v| v.as_f64()).unwrap_or(f64::NAN) > 0.0 || status(t, "status") != "pending").count(),
            "rows": g("rows"), "pages": g("pages"), "symbol": g("symbol"), "oldest": g("oldest"), "errors": errs.into_iter().skip(n.saturating_sub(3)).collect::<Vec<_>>(), "retryAt": g("retryAt")
        })
        .as_object()
        .cloned()
        .unwrap();
        drop(st);
        for (k, v) in self.public_config() {
            out.insert(k, v);
        }
        out.insert("depthYears".into(), self.st.lock().unwrap().head.get("depthYears").cloned().unwrap_or_else(crate::ipc::undef));
        Value::Object(out)
    }
    pub fn resume(self: &Arc<Self>) -> Value {
        if self.running() || !self.configured() || self.st.lock().unwrap().tasks.is_empty() {
            return self.snapshot();
        }
        {
            let mut st = self.st.lock().unwrap();
            st.set("status", json!("running"));
            st.set("userPaused", json!(false));
        }
        let job = Arc::new(AtomicBool::new(false));
        *self.running.lock().unwrap() = Some(job.clone());
        let me = self.clone();
        tokio::spawn(async move { me.run(job).await });
        self.snapshot()
    }
    pub fn pause(&self, user: bool) -> Value {
        {
            let mut st = self.st.lock().unwrap();
            if user {
                st.set("userPaused", json!(true));
            }
            if let Some(j) = self.running.lock().unwrap().as_ref() {
                j.store(true, Ordering::SeqCst);
                st.set("status", json!("stopping"));
            } else if !st.tasks.is_empty() {
                st.set("status", json!("paused"));
            }
        }
        let _ = self.save_now();
        self.snapshot()
    }
    pub async fn wait_stopped(&self) {
        while self.running() {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    }
    fn next(&self) -> Option<(Task, &'static str)> {
        let st = self.st.lock().unwrap();
        let tasks: Vec<Value> = st.tasks.iter().map(|t| Value::Object(t.lock().unwrap().clone())).collect();
        let pri = self.priority.lock().unwrap().clone();
        let (dt, tn) = *self.counters.lock().unwrap();
        let p = core::next_pick(&tasks, &pri, self.now(), dt, tn);
        {
            let mut c = self.counters.lock().unwrap();
            if p.deep_turn != 0.0 {
                c.0 = p.deep_turn;
            }
            if p.turn != 0.0 {
                c.1 = p.turn;
            }
        }
        p.index.map(|i| (st.tasks[i].clone(), p.mode))
    }
    /// page(): keep the original query with its token; advance only after the page is merged (commit)
    async fn page(&self, key: &str, secret: &str, t: &Task, mode: &str, params: Value) -> Result<(Vec<Value>, bool, Value, Option<String>), ApiErr> {
        let (saved, symbol) = {
            let m = t.lock().unwrap();
            (m.get("pagination").and_then(|p| p.get(mode)).cloned(), s_of(&m, "symbol"))
        };
        let saved_token = saved.as_ref().and_then(|s| s.get("token")).filter(|v| truthy(Some(v))).cloned();
        let mut query = saved.as_ref().and_then(|s| s.get("params")).filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| params.clone());
        let mut q = query.clone();
        if let Some(tok) = &saved_token {
            q["page_token"] = tok.clone();
        }
        let r = match self.request(key, secret, &symbol, q, false).await {
            Ok(r) => r,
            Err(e) => {
                if e.status != 400.0 || saved_token.is_none() {
                    return Err(e);
                }
                if let Some(Value::Object(p)) = t.lock().unwrap().get_mut("pagination") {
                    p.shift_remove(mode);
                }
                query = params.clone();
                self.request(key, secret, &symbol, params, false).await?
            }
        };
        let next = r.get("next_page_token").filter(|v| truthy(Some(v))).map(crate::jsutil::js_string);
        if next.is_some() && next.as_deref() == saved_token.as_ref().and_then(|v| v.as_str()) {
            return Err(ApiErr::new(l("ui.308741f09b93")));
        }
        let bars = r.get("bars").and_then(|b| b.as_array()).cloned().unwrap_or_default();
        let done = next.is_none();
        Ok((bars, done, query, next))
    }
    fn commit(t: &Task, mode: &str, query: Value, next: Option<String>) {
        let mut m = t.lock().unwrap();
        if !truthy(m.get("pagination")) {
            m.insert("pagination".into(), json!({}));
        }
        if let Some(Value::Object(p)) = m.get_mut("pagination") {
            match next {
                Some(n) => {
                    p.insert(mode.into(), json!({"params": query, "token": n}));
                }
                None => {
                    p.shift_remove(mode);
                }
            }
        }
    }
    fn rollup_rows(bars: &[Value]) -> Result<Value, ApiErr> {
        core::rollup_rows(&Value::Array(bars.to_vec())).map_err(|e| ApiErr::new(e.to_string()))
    }
    fn oldest_t(bars: &[Value]) -> String {
        let mut m = crate::jsutil::js_string(&bars[0]["t"]);
        for b in bars {
            let s = crate::jsutil::js_string(&b["t"]);
            if s < m {
                m = s;
            }
        }
        m
    }
    async fn step(self: &Arc<Self>, key: &str, secret: &str, t: &Task, mode: &str) -> Result<(), ApiErr> {
        let edge = self.now() - FRESH_MS;
        let tv = t.lock().unwrap().clone();
        let symbol = s_of(&tv, "symbol");
        let has_pag = |m: &Map<String, Value>, mode: &str| m.get("pagination").and_then(|p| p.get(mode)).is_some_and(|d| truthy(Some(d)));
        if mode == "deep" {
            let end = if truthy(tv.get("deepBefore")) { tv["deepBefore"].clone() } else { tv.get("start").cloned().unwrap_or(Value::Null) };
            if !has_pag(&tv, "deep") && (!truthy(tv.get("deepStart")) || parse_v(Some(&end)) <= parse_v(tv.get("deepStart"))) {
                t.lock().unwrap().insert("deepStatus".into(), json!("done"));
                return Ok(());
            }
            let (bars, done, query, next) = self.page(key, secret, t, "deep", json!({"timeframe": "15Min", "start": tv.get("deepStart").cloned().unwrap_or(Value::Null), "end": end, "limit": "10000", "sort": "desc"})).await?;
            if !bars.is_empty() {
                self.store.merge_rollup_bars(json!({"symbol": symbol, "adjusted": true, "interval": "15m", "writer": "alpaca"}), Self::rollup_rows(&bars)?).await?;
                let oldest = Self::oldest_t(&bars);
                let mut m = t.lock().unwrap();
                m.insert("deepBefore".into(), json!(iso(parse_date(&oldest) - 1000.0)));
                let dr = super::hub_common::num_or0(m.get("deepRows")) + bars.len() as f64;
                m.insert("deepRows".into(), num(dr));
                drop(m);
                self.st.lock().unwrap().inc("rows", bars.len() as f64);
            }
            Self::commit(t, "deep", query, next);
            self.st.lock().unwrap().inc("pages", 1.0);
            if done {
                t.lock().unwrap().insert("deepStatus".into(), json!("done"));
            }
            return Ok(());
        }
        if mode == "forward" {
            let own = self.store.writer_edge(&symbol, "alpaca", "15m").await?;
            let from = match own {
                Some(e) => e * 1000.0,
                None => {
                    let last = self.store.read_rollup(json!({"symbol": symbol, "interval": "15m", "limit": 1})).await?;
                    match last.as_array().and_then(|a| a.last()) {
                        Some(row) => super::hub_common::to_num(row.get(0)) * 1000.0,
                        None => parse_v(tv.get("start")),
                    }
                }
            };
            if !has_pag(&tv, "forward") && from >= edge {
                t.lock().unwrap().insert("forwardAt".into(), num(self.now()));
                return Ok(());
            }
            let (bars, done, query, next) = self.page(key, secret, t, "forward", json!({"timeframe": "15Min", "start": iso(from), "end": iso(edge), "limit": "10000", "sort": "asc"})).await?;
            if !bars.is_empty() {
                self.store.merge_rollup_bars(json!({"symbol": symbol, "interval": "15m", "adjusted": true, "writer": "alpaca"}), Self::rollup_rows(&bars)?).await?;
                let mut m = t.lock().unwrap();
                let r = super::hub_common::to_num(m.get("rows")) + bars.len() as f64;
                m.insert("rows".into(), num(r));
                m.insert("newest".into(), bars.last().unwrap()["t"].clone());
                drop(m);
                self.st.lock().unwrap().inc("rows", bars.len() as f64);
            }
            Self::commit(t, "forward", query, next);
            self.st.lock().unwrap().inc("pages", 1.0);
            if done {
                t.lock().unwrap().insert("forwardAt".into(), num(self.now()));
            }
            return Ok(());
        }
        let end = if truthy(tv.get("before")) { tv["before"].clone() } else { json!(iso(edge)) };
        let (bars, done, query, next) = self.page(key, secret, t, "back", json!({"timeframe": "15Min", "start": tv.get("start").cloned().unwrap_or(Value::Null), "end": end, "limit": "10000", "sort": "desc"})).await?;
        if !bars.is_empty() {
            self.store.merge_rollup_bars(json!({"symbol": symbol, "interval": "15m", "adjusted": true, "writer": "alpaca"}), Self::rollup_rows(&bars)?).await?;
            let oldest = Self::oldest_t(&bars);
            let now = self.now();
            let mut m = t.lock().unwrap();
            m.insert("oldest".into(), json!(oldest));
            if !truthy(m.get("before")) {
                m.insert("forwardAt".into(), num(now));
            }
            m.insert("before".into(), json!(iso(parse_date(&oldest) - 1000.0)));
            let r = super::hub_common::to_num(m.get("rows")) + bars.len() as f64;
            m.insert("rows".into(), num(r));
            drop(m);
            let mut st = self.st.lock().unwrap();
            st.set("oldest", json!(oldest));
            st.inc("rows", bars.len() as f64);
        }
        {
            let mut m = t.lock().unwrap();
            let p = super::hub_common::to_num(m.get("pages")) + 1.0;
            m.insert("pages".into(), num(p));
        }
        self.st.lock().unwrap().inc("pages", 1.0);
        Self::commit(t, "back", query, next);
        if done {
            t.lock().unwrap().insert("status".into(), json!("done"));
        }
        Ok(())
    }
    /// repairGaps(): reopen phases whose stored 15m months are missing
    pub async fn repair_gaps(self: &Arc<Self>) -> f64 {
        let now = self.now();
        let start = minute_start(now);
        let edge = iso(now - FRESH_MS);
        let mut reopened = 0.0;
        let tasks: Vec<Task> = self.st.lock().unwrap().tasks.clone();
        for t in tasks {
            let tv = t.lock().unwrap().clone();
            if status(&tv, "status") == "skipped" {
                continue;
            }
            let symbol = s_of(&tv, "symbol");
            let Ok(e) = self.store.roll_index(&self.store.roll_key(&symbol)).await else { continue };
            let Some(months) = e.get("months").and_then(|m| m.as_object()) else { continue };
            let have15: HashSet<String> = months.iter().filter(|(_, v)| v.get("intervals").and_then(|i| i.as_array()).is_some_and(|a| a.iter().any(|x| x == "15m"))).map(|(k, _)| k.clone()).collect();
            if status(&tv, "status") == "done" {
                let from = if truthy(tv.get("oldest")) && s_of(&tv, "oldest") > start { s_of(&tv, "oldest") } else { start.clone() };
                let ms = months_between(&from, &edge);
                if ms[..ms.len().saturating_sub(1)].iter().any(|m| !have15.contains(m)) {
                    let mut m = t.lock().unwrap();
                    m.insert("status".into(), json!("pending"));
                    m.insert("before".into(), Value::Null);
                    m.insert("forwardAt".into(), json!(0));
                    if let Some(Value::Object(p)) = m.get_mut("pagination") {
                        p.shift_remove("back");
                    }
                    reopened += 1.0;
                }
            }
            let tv = t.lock().unwrap().clone();
            if status(&tv, "deepStatus") == "done" && tv.get("deepRows").and_then(|v| v.as_f64()).unwrap_or(f64::NAN) > 0.0 && truthy(tv.get("deepStart")) {
                let ds = s_of(&tv, "deepStart");
                let oldest = if truthy(tv.get("deepBefore")) { iso(parse_v(tv.get("deepBefore")) + 1000.0) } else { ds.clone() };
                let from = if oldest > ds { oldest } else { ds.clone() };
                let to = if truthy(tv.get("start")) { s_of(&tv, "start") } else { start.clone() };
                let ms = months_between(&from, &to);
                if ms[..ms.len().saturating_sub(1)].iter().any(|m| !have15.contains(m)) {
                    let mut m = t.lock().unwrap();
                    m.insert("deepStatus".into(), json!("pending"));
                    m.insert("deepBefore".into(), Value::Null);
                    if let Some(Value::Object(p)) = m.get_mut("pagination") {
                        p.shift_remove("deep");
                    }
                    reopened += 1.0;
                }
            }
        }
        *self.repaired_at.lock().unwrap() = self.now();
        if reopened > 0.0 {
            self.save_soon();
        }
        reopened
    }
    async fn wait(&self, job: &AtomicBool, ms: f64) {
        let mut w = 0.0;
        while w < ms && !job.load(Ordering::SeqCst) {
            (self.sleep)(500.0).await;
            w += 500.0;
        }
    }
    async fn run(self: Arc<Self>, job: Arc<AtomicBool>) {
        let cancel = || job.load(Ordering::SeqCst);
        let mut streak = 0.0;
        self.repair_gaps().await;
        while !cancel() {
            let mut pick = self.next();
            if pick.is_none() && self.now() - *self.repaired_at.lock().unwrap() > 3600000.0 && self.repair_gaps().await > 0.0 {
                continue;
            }
            if pick.is_none() {
                {
                    let mut st = self.st.lock().unwrap();
                    st.set("status", json!("watching"));
                    st.set("symbol", Value::Null);
                }
                self.save_soon();
                self.wait(&job, 60000.0).await;
                continue;
            }
            let Some((key, secret)) = self.credentials() else {
                let mut st = self.st.lock().unwrap();
                st.set("status", json!("error"));
                st.push_error(json!({"message": l("ui.b1a72b7a5e48")}), usize::MAX);
                break;
            };
            let (t, mode) = pick.take().unwrap();
            {
                let sym = s_of(&t.lock().unwrap(), "symbol");
                let mut st = self.st.lock().unwrap();
                st.set("symbol", json!(sym));
                st.set("mode", json!(mode));
                st.set("status", json!("running"));
            }
            match self.step(&key, &secret, &t, mode).await {
                Ok(()) => {
                    streak = 0.0;
                    self.st.lock().unwrap().set("retryAt", Value::Null);
                    self.save_soon();
                }
                Err(e) => {
                    let status_n = if e.status.is_finite() { e.status } else { 0.0 };
                    let now = self.now();
                    let sym = s_of(&t.lock().unwrap(), "symbol");
                    self.st.lock().unwrap().push_error(json!({"symbol": sym, "message": e.message, "at": num(now)}), 20);
                    if [400.0, 404.0, 422.0].contains(&status_n) {
                        let mut m = t.lock().unwrap();
                        m.insert("status".into(), json!("skipped"));
                        m.insert("reason".into(), json!(e.message));
                        continue;
                    }
                    if status_n == 401.0 || status_n == 403.0 {
                        self.st.lock().unwrap().set("status", json!("error"));
                        let _ = self.save_now();
                        break;
                    }
                    streak += 1.0;
                    if streak >= 6.0 {
                        self.st.lock().unwrap().set("status", json!("error"));
                        let _ = self.save_now();
                        break;
                    }
                    let delay = if status_n == 429.0 { 15000.0 } else { (60000.0f64).min(2000.0 * 2f64.powf(streak)) };
                    {
                        let mut st = self.st.lock().unwrap();
                        st.set("status", json!("waiting"));
                        st.set("retryAt", num(now + delay));
                    }
                    self.wait(&job, delay).await;
                }
            }
        }
        {
            let mut st = self.st.lock().unwrap();
            if st.head.get("status").and_then(|v| v.as_str()) != Some("error") {
                st.set("status", json!("paused"));
            }
        }
        *self.running.lock().unwrap() = None;
        let _ = self.save_now();
    }
}
