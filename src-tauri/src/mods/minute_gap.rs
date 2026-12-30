//! Port of the JS part of `minute-gap.cjs` (drop-in `rust-host/proxy/minute-gap.cjs`): `fillMinuteGap` (newest Korean
//! 1-minute pages back to `since`) and `MinuteGapQueue` (one symbol at a time, chart symbols first, state file
//! `minute-gap.json`). Page statistics, sinceFor, topByCap, coverage, the not-on-Toss test: `penny_core::minute_gap`.
use super::history_download::ReqFn;
use super::hub_common::{iso, num, truthy, ApiErr, BoxFut};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const WINDOW: f64 = penny_core::minute_gap::WINDOW;
const PAGE: f64 = 200.0;
const MAX_PAGES: f64 = 400.0;
const DAY: f64 = 86400000.0;
const MISSING_AGE: f64 = DAY;

pub fn not_found(e: &ApiErr) -> bool {
    e.status == 404.0 || penny_core::minute_gap::not_found(&e.message)
}
pub fn since_for(through: Option<f64>, from: Option<f64>, now: f64) -> f64 {
    penny_core::minute_gap::since_for(through.filter(|x| x.is_finite()), from.filter(|x| x.is_finite()), now)
}
pub fn top_by_cap(symbols: &[String], shares: &Map<String, Value>, close: &Map<String, Value>, n: f64) -> Vec<String> {
    let mut seen = HashSet::new();
    let list: Vec<String> = symbols.iter().filter(|s| seen.insert((*s).clone())).cloned().collect();
    penny_core::minute_gap::top_by_cap(&list, shares, close, n)
}

pub struct FillArgs {
    pub symbol: String,
    pub request: ReqFn,
    pub since: f64,
    pub background: bool,
    pub max_pages: f64,
    pub cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    pub on_page: Arc<dyn Fn(Value) + Send + Sync>,
}

/// fillMinuteGap(): newest pages first until a page reaches `since`
pub async fn fill_minute_gap(a: FillArgs) -> Result<Value, ApiErr> {
    if !a.since.is_finite() {
        return Ok(json!({"symbol": a.symbol, "pages": 0, "rows": 0, "reached": false, "skipped": "no-since"}));
    }
    let mut before: Value = crate::ipc::undef();
    let (mut pages, mut rows) = (0.0, 0.0);
    let mut through: Option<f64> = None;
    while pages < a.max_pages && !(a.cancelled)() {
        let r = (a.request)(json!({"symbol": a.symbol, "interval": "1m", "count": PAGE, "before": before, "adjusted": true, "background": a.background, "requirePersist": true})).await?;
        pages += 1.0;
        let vals: Vec<Value> = r.get("candles").and_then(|c| c.as_array()).map(|a| a.iter().map(|c| c.get("timestamp").filter(|v| !v.is_null()).or_else(|| c.get("time")).cloned().unwrap_or(Value::Null)).collect()).unwrap_or_default();
        let Some(st) = penny_core::minute_gap::page_stats(&vals, a.since) else { break };
        let oldest = st[1];
        if through.is_none() {
            through = Some(st[2]);
        }
        rows += st[3];
        (a.on_page)(json!({"symbol": a.symbol, "pages": num(pages), "oldest": iso(oldest), "since": iso(a.since)}));
        if oldest <= a.since {
            let th = through.unwrap();
            return Ok(json!({"symbol": a.symbol, "pages": num(pages), "rows": num(rows), "reached": true, "since": num(a.since), "through": num(th), "span": num(th - a.since)}));
        }
        let next = if truthy(r.get("nextBefore")) { r["nextBefore"].clone() } else { json!(iso(oldest)) };
        if super::hub_common::js_eq(Some(&next), Some(&before)) {
            break;
        }
        before = next;
    }
    Ok(json!({"symbol": a.symbol, "pages": num(pages), "rows": num(rows), "reached": false, "since": num(a.since), "through": null}))
}

pub struct FillOpts {
    pub urgent: bool,
    pub through: Option<f64>,
    pub from: Option<f64>,
    pub cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
}
pub type FillFn = Arc<dyn Fn(String, FillOpts) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;
pub type DoneFn = Arc<dyn Fn(Value) -> BoxFut<()> + Send + Sync>;

struct Q {
    queue: Vec<String>,
    urgent: HashSet<String>,
    running: bool,
    last: Map<String, Value>,
    through: Map<String, Value>,
    from: Map<String, Value>,
    missing: Map<String, Value>,
    current: Option<String>,
    errors: f64,
    last_result: Value,
    last_error: Value,
}

pub struct MinuteGapQueue {
    fill: FillFn,
    enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    on_done: DoneFn,
    file: Option<PathBuf>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    q: Mutex<Q>,
    urgent_seq: AtomicU64,
    /// set by toss-backend's onPage (`minuteGaps.progress = p`)
    pub progress: Mutex<Value>,
}

fn obj(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(|v| v.as_object()).cloned().unwrap_or_default()
}

impl MinuteGapQueue {
    pub fn new(fill: FillFn, enabled: Arc<dyn Fn() -> bool + Send + Sync>, on_done: DoneFn, file: Option<PathBuf>, now: Arc<dyn Fn() -> f64 + Send + Sync>) -> Arc<MinuteGapQueue> {
        let mut q = Q { queue: vec![], urgent: HashSet::new(), running: false, last: Map::new(), through: Map::new(), from: Map::new(), missing: Map::new(), current: None, errors: 0.0, last_result: Value::Null, last_error: Value::Null };
        if let Some(f) = &file {
            if let Some(s) = std::fs::read_to_string(f).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
                q.last = obj(s.get("last"));
                q.through = obj(s.get("through"));
                q.from = obj(s.get("from"));
                q.missing = obj(s.get("missing"));
            }
        }
        Arc::new(MinuteGapQueue { fill, enabled, on_done, file, now, q: Mutex::new(q), urgent_seq: AtomicU64::new(0), progress: Mutex::new(Value::Null) })
    }
    fn now(&self) -> f64 {
        (self.now)()
    }
    fn save_locked(&self, q: &Q) {
        let Some(f) = &self.file else { return };
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let body = json!({"version": 3, "last": q.last, "through": q.through, "from": q.from, "missing": q.missing});
        let _ = std::fs::write(f, body.to_string());
    }
    /// add(symbols, {front, minAge}) -> how many were queued
    pub fn add(self: &Arc<Self>, symbols: &[Value], front: bool, min_age: f64) -> f64 {
        let now = self.now();
        let mut n = 0.0;
        {
            let mut q = self.q.lock().unwrap();
            for raw in symbols {
                let s = if truthy(Some(raw)) { super::ui_common::js_trim(&crate::jsutil::js_string(raw)).to_uppercase() } else { String::new() };
                if s.is_empty() || q.current.as_deref() == Some(s.as_str()) {
                    continue;
                }
                if now - super::hub_common::num_or0(q.last.get(&s)) < min_age {
                    continue;
                }
                if !front && now - super::hub_common::num_or0(q.missing.get(&s)) < MISSING_AGE {
                    continue;
                }
                if let Some(i) = q.queue.iter().position(|x| *x == s) {
                    if !front {
                        continue;
                    }
                    q.queue.remove(i);
                }
                if front {
                    q.queue.insert(0, s.clone());
                    q.urgent.insert(s);
                    self.urgent_seq.fetch_add(1, Ordering::SeqCst);
                } else {
                    q.queue.push(s);
                }
                n += 1.0;
            }
        }
        if n > 0.0 {
            self.pump_start();
        }
        n
    }
    fn pump_start(self: &Arc<Self>) {
        {
            let mut q = self.q.lock().unwrap();
            if q.running {
                return;
            }
            q.running = true;
        }
        let me = self.clone();
        tokio::spawn(async move { me.pump().await });
    }
    async fn pump(self: Arc<Self>) {
        loop {
            let (s, urgent) = {
                let mut q = self.q.lock().unwrap();
                if q.queue.is_empty() || !(self.enabled)() {
                    q.running = false;
                    return;
                }
                let s = q.queue.remove(0);
                let urgent = q.urgent.remove(&s);
                q.current = Some(s.clone());
                (s, urgent)
            };
            let seq = self.urgent_seq.load(Ordering::SeqCst);
            let me = self.clone();
            let yielded: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || me.urgent_seq.load(Ordering::SeqCst) != seq);
            let (through, from) = {
                let q = self.q.lock().unwrap();
                (q.through.get(&s).and_then(|v| v.as_f64()), q.from.get(&s).and_then(|v| v.as_f64()))
            };
            let r = (self.fill)(s.clone(), FillOpts { urgent, through, from, cancelled: yielded.clone() }).await;
            match r {
                Ok(r) => {
                    if !truthy(r.get("reached")) && yielded() {
                        {
                            let mut q = self.q.lock().unwrap();
                            if urgent {
                                let k = q.queue.iter().position(|x| !q.urgent.contains(x)).unwrap_or(q.queue.len());
                                q.queue.insert(k, s.clone());
                                q.urgent.insert(s.clone());
                            } else {
                                q.queue.push(s.clone());
                            }
                        }
                        (self.on_done)(r).await;
                        self.q.lock().unwrap().current = None;
                        continue;
                    }
                    {
                        let now = self.now();
                        let mut q = self.q.lock().unwrap();
                        q.last_result = r.clone();
                        q.last_error = Value::Null;
                        q.last.insert(s.clone(), num(now));
                        let th = r.get("through").and_then(|v| v.as_f64());
                        if truthy(r.get("reached")) && th.is_some_and(|x| x.is_finite()) {
                            let prev = q.through.get(&s).and_then(|v| v.as_f64());
                            let since = r.get("since").and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
                            let f = q.from.get(&s).and_then(|v| v.as_f64());
                            let nf = match (prev, f) {
                                (Some(p), Some(f)) if p.is_finite() && f.is_finite() && since <= p => f.min(since),
                                _ => since,
                            };
                            q.from.insert(s.clone(), num(nf));
                            q.through.insert(s.clone(), r["through"].clone());
                        }
                        q.errors = 0.0;
                        self.save_locked(&q);
                    }
                    (self.on_done)(r).await;
                }
                Err(e) => {
                    let mut q = self.q.lock().unwrap();
                    q.last_error = json!({"symbol": s, "message": crate::jsutil::slice16(&e.message, 300)});
                    if not_found(&e) {
                        let now = self.now();
                        q.missing.insert(s.clone(), num(now));
                        self.save_locked(&q);
                    } else {
                        q.errors += 1.0;
                        if q.errors >= 5.0 {
                            q.queue.clear();
                            q.urgent.clear();
                        }
                    }
                }
            }
            self.q.lock().unwrap().current = None;
        }
    }
    pub fn clear(&self) {
        let mut q = self.q.lock().unwrap();
        q.last = Map::new();
        q.through = Map::new();
        q.from = Map::new();
        q.missing = Map::new();
        q.queue.clear();
        q.urgent.clear();
        self.save_locked(&q);
    }
    pub fn snapshot(&self) -> Value {
        let q = self.q.lock().unwrap();
        let p = self.progress.lock().unwrap().clone();
        json!({"running": q.running, "current": q.current, "waiting": q.queue.len(), "lastResult": q.last_result, "lastError": q.last_error, "progress": if truthy(Some(&p)) { p } else { Value::Null }})
    }
    pub fn coverage(&self, symbols: &[String]) -> Value {
        let now = self.now();
        let q = self.q.lock().unwrap();
        let (total, done) = penny_core::minute_gap::coverage(symbols, &q.from, &q.through, &q.missing, now);
        let err = q.last_error.get("message").cloned().filter(|m| truthy(Some(m))).unwrap_or(Value::Null);
        json!({"total": total, "done": done, "running": q.running, "current": q.current, "waiting": q.queue.len(), "windowDays": (WINDOW / DAY).round(), "error": err})
    }
}
