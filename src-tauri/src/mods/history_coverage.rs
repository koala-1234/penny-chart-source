//! Port of the worker of `history-coverage.cjs` (drop-in `rust-host/proxy/history-coverage.cjs`): one resumable warm-up per app
//! that fills a symbol's last 24 months of intraday history (Toss 1-minute pages, or Alpaca 15Min with a key), committing the
//! cursor only after the page is durable; tasks in `history-coverage.json`. Floor / symbol check / task file / ensure()
//! decision: `penny_core::history_coverage`.
//! JS iterates the live `Map` of tasks (a task added while the worker runs is still visited): an index walk over the
//! insertion-ordered list does the same.
use super::history_download::ReqFn;
use super::hub_common::{iso, num, parse_v, truthy, ApiErr, BoxFut, CandleStore};
use super::main_locale::t;
use penny_core::history_coverage::{self as core, Ensure};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Task = Arc<Mutex<Map<String, Value>>>;

pub fn floor_of(now: f64) -> f64 {
    core::floor_of(now)
}

pub struct HistoryCoverage {
    store: Arc<dyn CandleStore>,
    file: Option<PathBuf>,
    toss: ReqFn,
    alpaca: Option<Arc<super::alpaca_history::AlpacaHistory>>,
    enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    on_change: Arc<dyn Fn(String) + Send + Sync>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
    tasks: Mutex<Vec<(String, Task)>>,
    stopped: AtomicBool,
    running: AtomicBool,
}

pub struct Options {
    pub store: Arc<dyn CandleStore>,
    pub file: Option<PathBuf>,
    pub toss: ReqFn,
    pub alpaca: Option<Arc<super::alpaca_history::AlpacaHistory>>,
    pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    pub on_change: Arc<dyn Fn(String) + Send + Sync>,
    pub now: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
}

impl HistoryCoverage {
    pub fn new(o: Options) -> Arc<HistoryCoverage> {
        let mut tasks: Vec<(String, Task)> = vec![];
        if let Some(f) = &o.file {
            for t in core::load_tasks(f) {
                let sym = crate::jsutil::js_string(t.get("symbol").unwrap_or(&Value::Null));
                let task = Arc::new(Mutex::new(t.as_object().cloned().unwrap_or_default()));
                match tasks.iter_mut().find(|(k, _)| *k == sym) {
                    Some(e) => e.1 = task,
                    None => tasks.push((sym, task)),
                }
            }
        }
        let vals: Vec<Value> = tasks.iter().map(|(_, t)| Value::Object(t.lock().unwrap().clone())).collect();
        for s in core::held_symbols(&vals) {
            o.store.hold_minutes(&s, true);
        }
        Arc::new(HistoryCoverage { store: o.store, file: o.file, toss: o.toss, alpaca: o.alpaca, enabled: o.enabled, on_change: o.on_change, now: o.now, sleep: o.sleep, tasks: Mutex::new(tasks), stopped: AtomicBool::new(false), running: AtomicBool::new(false) })
    }
    fn now(&self) -> f64 {
        (self.now)()
    }
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
    pub fn save(&self) {
        let Some(f) = &self.file else { return };
        let list: Vec<Value> = self.tasks.lock().unwrap().iter().map(|(_, t)| Value::Object(t.lock().unwrap().clone())).collect();
        let _ = core::save_tasks_raw(f, &Value::Array(list).to_string());
    }
    pub fn snapshot(&self) -> Value {
        json!({"running": self.running.load(Ordering::SeqCst), "tasks": self.tasks.lock().unwrap().iter().map(|(_, t)| Value::Object(t.lock().unwrap().clone())).collect::<Vec<_>>()})
    }
    pub fn ensure(self: &Arc<Self>, symbol: &str) {
        let symbol = symbol.to_uppercase();
        if !core::valid_symbol(&symbol) || !(self.enabled)() {
            return;
        }
        let existing = self.tasks.lock().unwrap().iter().find(|(k, _)| *k == symbol).map(|(_, t)| t.clone());
        let ev = existing.as_ref().map(|t| Value::Object(t.lock().unwrap().clone()));
        match core::ensure_step(ev.as_ref(), &symbol, self.now()) {
            Ensure::Skip => return,
            Ensure::Create(task) => {
                {
                    let mut tasks = self.tasks.lock().unwrap();
                    let nt = Arc::new(Mutex::new(task.as_object().cloned().unwrap_or_default()));
                    match tasks.iter_mut().find(|(k, _)| *k == symbol) {
                        Some(e) => e.1 = nt,
                        None => tasks.push((symbol.clone(), nt)),
                    }
                }
                self.save();
            }
            Ensure::Keep { reset } => {
                if reset {
                    if let Some(t) = existing {
                        t.lock().unwrap().insert("status".into(), json!("pending"));
                    }
                }
            }
        }
        if !self.running.load(Ordering::SeqCst) && !self.stopped() {
            self.running.store(true, Ordering::SeqCst);
            let me = self.clone();
            tokio::spawn(async move {
                me.run().await;
                me.running.store(false, Ordering::SeqCst);
            });
        }
    }
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.save();
    }
    /// persistMinutes(): 1-minute rows inside the 24-month floor go to the store (held from compaction 5 minutes)
    pub async fn persist_minutes(&self, symbol: &str, candles: &[Value]) -> Result<(), ApiErr> {
        let floor = floor_of(self.now());
        let rows: Vec<Value> = candles.iter().filter(|c| parse_v(c.get("timestamp")) / 1000.0 - 60.0 >= floor).cloned().collect();
        if rows.is_empty() {
            return Ok(());
        }
        self.store.lease_minutes(symbol, Some(self.now() + 300000.0));
        self.store.merge(json!({"symbol": symbol, "interval": "1m", "adjusted": true, "skipAdjustCheck": true}), json!({"candles": rows})).await?;
        Ok(())
    }
    fn set(t: &Task, k: &str, v: Value) {
        t.lock().unwrap().insert(k.into(), v);
    }
    fn get(t: &Task, k: &str) -> Option<Value> {
        t.lock().unwrap().get(k).cloned()
    }
    fn add(t: &Task, k: &str, by: f64) {
        let mut m = t.lock().unwrap();
        let v = super::hub_common::to_num(m.get(k)) + by;
        m.insert(k.into(), num(v));
    }
    async fn run(self: &Arc<Self>) {
        let mut i = 0;
        loop {
            let Some(t) = self.tasks.lock().unwrap().get(i).map(|(_, t)| t.clone()) else { break };
            i += 1;
            if self.stopped() || !(self.enabled)() {
                break;
            }
            if Self::get(&t, "status").and_then(|v| v.as_str().map(String::from)).as_deref() != Some("pending") {
                continue;
            }
            let symbol = crate::jsutil::js_string(&Self::get(&t, "symbol").unwrap_or(Value::Null));
            Self::set(&t, "status", json!("running"));
            self.store.hold_minutes(&symbol, true);
            if let Err(e) = self.work(&t, &symbol).await {
                Self::set(&t, "status", json!("error"));
                Self::set(&t, "error", json!(e.message));
                Self::set(&t, "checkedAt", num(self.now()));
                self.save();
            }
            // finally
            let st = Self::get(&t, "status").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
            let finished = st == "complete" || st == "unavailable";
            if finished {
                self.store.hold_minutes(&symbol, false);
                self.store.lease_minutes(&symbol, None);
            }
            let tail = async {
                self.store.flush_rollups().await?;
                self.store.compact_minutes(vec![symbol.clone()]).await?;
                Ok::<(), ApiErr>(())
            };
            match tail.await {
                Ok(()) => {
                    if finished {
                        (self.on_change)(symbol.clone());
                    }
                }
                Err(e) => {
                    Self::set(&t, "status", json!("error"));
                    Self::set(&t, "error", json!(e.message));
                    self.store.hold_minutes(&symbol, true);
                    self.save();
                }
            }
        }
    }
    async fn work(self: &Arc<Self>, t: &Task, symbol: &str) -> Result<(), ApiErr> {
        let saved = self.store.read_rollup(json!({"symbol": symbol, "interval": "1h", "limit": 20000})).await?;
        let rows = saved.as_array().cloned().unwrap_or_default();
        if !truthy(Self::get(t, "before").as_ref()) {
            let mut edge = rows.first().and_then(|r| r.get(0)).and_then(|v| v.as_f64());
            for i in 1..rows.len() {
                let (a, b) = (rows[i][0].as_f64().unwrap_or(f64::NAN), rows[i - 1][0].as_f64().unwrap_or(f64::NAN));
                if a - b > 10.0 * 86400.0 {
                    edge = Some(a + 3600.0);
                    break;
                }
            }
            let at = match edge {
                Some(e) => e + 3600.0,
                None => self.now() / 1000.0,
            };
            Self::set(t, "before", json!(iso(at * 1000.0)));
        }
        let floor = super::hub_common::to_num(Self::get(t, "floor").as_ref());
        if parse_v(Self::get(t, "before").as_ref()) / 1000.0 <= floor + 3600.0 {
            Self::set(t, "status", json!("complete"));
            Self::set(t, "checkedAt", num(self.now()));
            self.save();
            return Ok(());
        }
        let alpaca = self.alpaca.clone().filter(|a| a.configured() && symbol.starts_with(|c: char| c.is_ascii_uppercase()));
        if let Some(alpaca) = alpaca {
            let (me, tt, sym) = (self.clone(), t.clone(), symbol.to_string());
            let on_bars: super::alpaca_history::OnBars = Arc::new(move |bars: Vec<Value>| {
                let (me, tt, sym) = (me.clone(), tt.clone(), sym.clone());
                Box::pin(async move {
                    if me.stopped() {
                        return Ok(());
                    }
                    let rows: Vec<Value> = bars.iter().map(|b| json!([num(parse_v(b.get("t")) / 1000.0), b["o"], b["h"], b["l"], b["c"], b["v"]])).collect();
                    me.store.merge_rollup_bars(json!({"symbol": sym, "interval": "15m", "writer": "alpaca"}), Value::Array(rows)).await?;
                    Self::add(&tt, "rows", bars.len() as f64);
                    Self::add(&tt, "pages", 1.0);
                    me.save();
                    Ok(())
                }) as BoxFut<Result<(), ApiErr>>
            });
            let me2 = self.clone();
            let before = crate::jsutil::js_string(&Self::get(t, "before").unwrap_or(Value::Null));
            alpaca.fetch_range(symbol, "15Min", &iso(floor * 1000.0), &before, on_bars, Arc::new(move || me2.stopped())).await?;
            let check = self.store.read_rollup(json!({"symbol": symbol, "interval": "1h", "limit": 20000})).await?;
            let first = check.as_array().and_then(|a| a.first()).and_then(|r| r.get(0)).and_then(|v| v.as_f64());
            let st = if self.stopped() { "pending" } else if first.is_some_and(|f| f <= floor + 10.0 * 86400.0) { "complete" } else { "unavailable" };
            Self::set(t, "status", json!(st));
            if st == "unavailable" {
                Self::set(t, "reason", json!(t_("en103.main.histcov.short")));
            }
        } else {
            while !self.stopped() && (self.enabled)() {
                let mut cursor = Self::get(t, "before").unwrap_or(Value::Null);
                let mut batch: Vec<Value> = vec![];
                let (mut pages, mut reached, mut exhausted) = (0.0, false, false);
                let mut n = 0;
                while n < 10 && !self.stopped() {
                    n += 1;
                    let r = (self.toss)(json!({"symbol": symbol, "interval": "1m", "count": 200, "before": cursor, "adjusted": true, "transient": true, "background": true})).await?;
                    let rows: Vec<Value> = r.get("candles").and_then(|c| c.as_array()).cloned().unwrap_or_default();
                    batch.extend(rows.iter().cloned());
                    pages += 1.0;
                    let oldest = rows.iter().fold(f64::INFINITY, |a, c| a.min(parse_v(c.get("timestamp")) / 1000.0 - 60.0));
                    reached = oldest <= floor;
                    exhausted = rows.is_empty() || !truthy(r.get("nextBefore"));
                    if truthy(r.get("nextBefore")) && parse_v(r.get("nextBefore")) >= parse_v(Some(&cursor)) {
                        return Err(ApiErr::new(t_("en103.main.histcov.stuck")));
                    }
                    if truthy(r.get("nextBefore")) {
                        cursor = r["nextBefore"].clone();
                    }
                    if reached || exhausted {
                        break;
                    }
                    (self.sleep)(0.0).await;
                }
                if !batch.is_empty() {
                    self.persist_minutes(symbol, &batch).await?;
                }
                self.store.flush_rollups().await?;
                Self::set(t, "before", cursor);
                Self::add(t, "pages", pages);
                Self::add(t, "rows", batch.len() as f64);
                Self::set(t, "checkedAt", num(self.now()));
                self.save();
                if reached || exhausted {
                    Self::set(t, "status", json!(if reached { "complete" } else { "unavailable" }));
                    if exhausted && !reached {
                        Self::set(t, "reason", json!(t_("en103.main.histcov.end")));
                    } else {
                        // JS assigns `undefined`: the key stays, JSON drops it
                        Self::set(t, "reason", crate::ipc::undef());
                    }
                    break;
                }
                (self.sleep)(20.0).await;
            }
            if self.stopped() {
                Self::set(t, "status", json!("pending"));
            }
        }
        Self::set(t, "checkedAt", num(self.now()));
        self.save();
        Ok(())
    }
}

fn t_(key: &str) -> String {
    t(key, &[])
}
