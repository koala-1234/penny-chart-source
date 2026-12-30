//! Port of the run loop of `history-prefetch.cjs` (drop-in `rust-host/proxy/history-prefetch.cjs`): pages of recent candles for
//! a symbol list through the injected `request`, 350 ms apart; the state the UI polls. Argument rules: `penny_core::history_prefetch`.
use super::history_download::ReqFn;
use super::hub_common::{num, parse_date, BoxFut};
use super::main_locale::t;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct HistoryPrefetch {
    request: ReqFn,
    has_credentials: Arc<dyn Fn() -> bool + Send + Sync>,
    sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
    state: Mutex<Map<String, Value>>,
    running: Mutex<Option<Arc<AtomicBool>>>,
}

impl HistoryPrefetch {
    pub fn new(request: ReqFn, has_credentials: Arc<dyn Fn() -> bool + Send + Sync>, sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>) -> Arc<HistoryPrefetch> {
        Arc::new(HistoryPrefetch { request, has_credentials, sleep, state: Mutex::new(json!({"status": "idle", "completed": 0, "total": 0, "pages": 0, "errors": []}).as_object().cloned().unwrap()), running: Mutex::new(None) })
    }
    pub fn running(&self) -> bool {
        self.running.lock().unwrap().is_some()
    }
    pub fn snapshot(&self) -> Value {
        Value::Object(self.state.lock().unwrap().clone())
    }
    /// start({symbols, interval='1d', pages=7})
    pub fn start(self: &Arc<Self>, req: &Value) -> Result<Value, String> {
        if self.running() {
            return Err(t("en103.main.histPre.running", &[]));
        }
        if !(self.has_credentials)() {
            return Err(t("en103.main.histPre.toss", &[]));
        }
        let symbols = req.get("symbols").filter(|v| !crate::ipc::is_undef(v));
        if symbols.is_some_and(|s| super::hub_common::truthy(Some(s)) && !s.is_array()) {
            return Err("(symbols || []).map is not a function".into());
        }
        let list: Vec<String> = symbols.and_then(|s| s.as_array()).map(|a| a.iter().map(crate::jsutil::js_string).collect()).unwrap_or_default();
        let interval = match req.get("interval") {
            None | Some(Value::Null) => Value::String("1d".into()),
            Some(v) if crate::ipc::is_undef(v) => Value::String("1d".into()),
            Some(v) => v.clone(),
        };
        let pages = match req.get("pages") {
            None => 7.0,
            Some(v) if crate::ipc::is_undef(v) => 7.0,
            Some(v) => super::hub_common::to_num(Some(v)),
        };
        let Some(list) = penny_core::history_prefetch::validate(&list, interval.as_str().unwrap_or("\u{0}"), pages) else {
            return Err(t("en103.main.histPre.list", &[]));
        };
        *self.state.lock().unwrap() = json!({"status": "running", "completed": 0, "total": list.len(), "pages": 0, "symbol": "", "errors": [], "interval": interval}).as_object().cloned().unwrap();
        // JS `void this.run()` names the first symbol synchronously, before start() returns its snapshot
        self.state.lock().unwrap().insert("symbol".into(), json!(list[0]));
        let job = Arc::new(AtomicBool::new(false));
        *self.running.lock().unwrap() = Some(job.clone());
        let me = self.clone();
        let iv = interval.as_str().unwrap_or("").to_string();
        tokio::spawn(async move { me.run(job, list, iv, pages).await });
        Ok(self.snapshot())
    }
    pub fn stop(&self) -> Value {
        if let Some(j) = self.running.lock().unwrap().as_ref() {
            j.store(true, Ordering::SeqCst);
            self.state.lock().unwrap().insert("status".into(), json!("stopping"));
        }
        self.snapshot()
    }
    fn bump(&self, k: &str) {
        let mut s = self.state.lock().unwrap();
        let v = s.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0) + 1.0;
        s.insert(k.into(), num(v));
    }
    async fn run(self: Arc<Self>, job: Arc<AtomicBool>, symbols: Vec<String>, interval: String, budget: f64) {
        let cancelled = || job.load(Ordering::SeqCst);
        for symbol in symbols {
            if cancelled() {
                break;
            }
            self.state.lock().unwrap().insert("symbol".into(), json!(symbol));
            let mut before: Option<String> = None;
            let mut page = 0.0;
            let mut failed: Option<String> = None;
            while page < budget && !cancelled() {
                (self.sleep)(350.0).await;
                if cancelled() {
                    break;
                }
                let req = json!({"symbol": symbol, "interval": interval, "count": 200, "before": before.clone().map(Value::String).unwrap_or_else(crate::ipc::undef), "adjusted": true});
                match (self.request)(req).await {
                    Err(e) => {
                        failed = Some(e.message);
                        break;
                    }
                    Ok(r) => {
                        self.bump("pages");
                        let has = r.get("candles").and_then(|c| c.as_array()).is_some_and(|a| !a.is_empty());
                        if !has || !super::hub_common::truthy(r.get("nextBefore")) {
                            break;
                        }
                        let next = crate::jsutil::js_string(&r["nextBefore"]);
                        if let Some(b) = &before {
                            if parse_date(&next) >= parse_date(b) {
                                break;
                            }
                        }
                        before = Some(next);
                    }
                }
                page += 1.0;
            }
            if let Some(message) = failed {
                let mut s = self.state.lock().unwrap();
                let mut errs = s.get("errors").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                errs.push(json!({"symbol": symbol, "message": message}));
                let n = errs.len();
                s.insert("errors".into(), Value::Array(errs));
                if n >= 5 {
                    job.store(true, Ordering::SeqCst);
                    break;
                }
            }
            if !cancelled() {
                self.bump("completed");
            }
        }
        let status = if cancelled() { "stopped" } else { "complete" };
        self.state.lock().unwrap().insert("status".into(), json!(status));
        *self.running.lock().unwrap() = None;
    }
}
