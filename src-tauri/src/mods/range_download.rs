//! Port of the JS part of `range-download.cjs` (drop-in `rust-host/proxy/range-download.cjs`): the "download a range" job
//! (store pins, Alpaca and Toss paging, the polled state and its ko-KR row count). Request rules: `penny_core::range_download::parse`.
use super::alpaca_history::{is_us, AlpacaHistory, OnBars};
use super::hub_common::{parse_date, parse_v, ApiErr, BoxFut, CandleStore};
use super::main_locale::l;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub type TossCandles = Arc<dyn Fn(Value) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;

pub struct RangeDownload {
    store: Arc<dyn CandleStore>,
    alpaca: Arc<AlpacaHistory>,
    toss_candles: TossCandles,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    job: Mutex<Option<Arc<AtomicBool>>>,
    state: Mutex<Map<String, Value>>,
}

fn localize(parts: &Value) -> String {
    parts.as_array().map(|a| a.iter().map(|p| match p.as_str() {
        Some(s) if s.starts_with('@') => l(&s[1..]),
        Some(s) => s.to_string(),
        None => crate::jsutil::js_string(p),
    }).collect()).unwrap_or_default()
}

impl RangeDownload {
    pub fn new(store: Arc<dyn CandleStore>, alpaca: Arc<AlpacaHistory>, toss_candles: TossCandles, now: Arc<dyn Fn() -> f64 + Send + Sync>) -> Arc<RangeDownload> {
        Arc::new(RangeDownload { store, alpaca, toss_candles, now, job: Mutex::new(None), state: Mutex::new(json!({"status": "idle", "jobs": [], "errors": []}).as_object().cloned().unwrap()) })
    }
    pub fn snapshot(&self) -> Value {
        let s = self.state.lock().unwrap();
        let g = |k: &str| s.get(k).cloned().unwrap_or_else(crate::ipc::undef);
        let n = |k: &str| s.get(k).filter(|v| super::hub_common::truthy(Some(v))).cloned().unwrap_or(json!(0));
        let errs = s.get("errors").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        let k = errs.len();
        json!({"status": g("status"), "interval": g("interval"), "from": g("from"), "to": g("to"), "symbol": g("symbol"), "done": n("done"), "total": n("total"), "rows": n("rows"),
            "errors": errs.into_iter().skip(k.saturating_sub(5)).collect::<Vec<_>>(), "message": s.get("message").filter(|v| super::hub_common::truthy(Some(v))).cloned().unwrap_or(json!(""))})
    }
    pub fn parse(&self, req: &Value) -> Result<Map<String, Value>, ApiErr> {
        let items: Vec<String> = match req.get("symbols") {
            Some(Value::Array(a)) => a.iter().map(crate::jsutil::js_string).collect(),
            v => {
                let s = if super::hub_common::truthy(v) { crate::jsutil::js_string(v.unwrap()) } else { String::new() };
                s.split(|c: char| c == ',' || c.is_whitespace()).map(String::from).collect()
            }
        };
        let js_str = |v: Option<&Value>| match v {
            None => "undefined".to_string(),
            Some(v) if crate::ipc::is_undef(v) => "undefined".to_string(),
            Some(v) => crate::jsutil::js_string(v),
        };
        let interval = req.get("interval").and_then(|v| v.as_str());
        let r = penny_core::range_download::parse(&items, &js_str(req.get("from")), &js_str(req.get("to")), interval, (self.now)());
        if let Some(e) = r.get("err") {
            return Err(ApiErr::new(localize(e)));
        }
        Ok(r.get("ok").and_then(|v| v.as_object()).cloned().unwrap_or_default())
    }
    pub fn start(self: &Arc<Self>, req: &Value) -> Result<Value, ApiErr> {
        if self.job.lock().unwrap().is_some() {
            return Err(ApiErr::new(l("ui.53f9432f1264")));
        }
        let p = self.parse(req)?;
        let symbols: Vec<String> = p.get("symbols").and_then(|s| s.as_array()).map(|a| a.iter().map(crate::jsutil::js_string).collect()).unwrap_or_default();
        if symbols.iter().any(|s| is_us(s)) && !self.alpaca.configured() {
            return Err(ApiErr::new(l("ui.b1cd10c961d2")));
        }
        let mut st = Map::new();
        st.insert("status".into(), json!("running"));
        for (k, v) in &p {
            st.insert(k.clone(), v.clone());
        }
        for (k, v) in [("total", json!(symbols.len())), ("done", json!(0)), ("rows", json!(0)), ("errors", json!([])), ("message", json!(""))] {
            st.insert(k.into(), v);
        }
        *self.state.lock().unwrap() = st;
        let job = Arc::new(AtomicBool::new(false));
        *self.job.lock().unwrap() = Some(job.clone());
        let me = self.clone();
        let from = p.get("from").map(crate::jsutil::js_string).unwrap_or_default();
        let to = p.get("to").map(crate::jsutil::js_string).unwrap_or_default();
        let interval = p.get("interval").map(crate::jsutil::js_string).unwrap_or_default();
        tokio::spawn(async move { me.run(job, symbols, from, to, interval).await });
        Ok(self.snapshot())
    }
    pub fn cancel(&self) -> Value {
        if let Some(j) = self.job.lock().unwrap().as_ref() {
            j.store(true, Ordering::SeqCst);
            self.state.lock().unwrap().insert("status".into(), json!("stopping"));
        }
        self.snapshot()
    }
    pub fn running(&self) -> bool {
        self.job.lock().unwrap().is_some()
    }
    async fn run(self: Arc<Self>, job: Arc<AtomicBool>, symbols: Vec<String>, from: String, to: String, interval: String) {
        for symbol in &symbols {
            if job.load(Ordering::SeqCst) {
                break;
            }
            self.state.lock().unwrap().insert("symbol".into(), json!(symbol));
            let r: Result<f64, ApiErr> = async {
                self.store.add_pin(json!({"symbol": symbol, "kind": interval, "from": from, "to": to})).await?;
                if is_us(symbol) { self.from_alpaca(&job, symbol, &from, &to, &interval).await } else { self.from_toss(&job, symbol, &from, &to).await }
            }
            .await;
            let mut st = self.state.lock().unwrap();
            match r {
                Ok(rows) => {
                    let v = super::hub_common::to_num(st.get("rows")) + rows;
                    st.insert("rows".into(), super::hub_common::num(v));
                }
                Err(e) => {
                    if let Some(Value::Array(a)) = st.get_mut("errors") {
                        a.push(json!({"symbol": symbol, "message": e.message}));
                    }
                }
            }
            let d = super::hub_common::to_num(st.get("done")) + 1.0;
            st.insert("done".into(), super::hub_common::num(d));
        }
        let cancelled = job.load(Ordering::SeqCst);
        let kr_note = if symbols.iter().any(|s| !is_us(s)) { l("ui.22c8dc4e5dbb") } else { String::new() };
        {
            let mut st = self.state.lock().unwrap();
            let has_err = st.get("errors").and_then(|e| e.as_array()).is_some_and(|a| !a.is_empty());
            st.insert("status".into(), json!(if cancelled { "stopped" } else if has_err { "partial" } else { "complete" }));
            let rows = super::discord_alerts::ko_number(super::hub_common::to_num(st.get("rows")));
            let msg = format!("{}{}{}{}{}", if cancelled { l("ui.aa5e412cef52") } else { String::new() }, l("ui.80ad814b18d6"), rows, l("ui.1e0fd2dd7f5a"), kr_note);
            st.insert("message".into(), json!(msg));
            st.insert("symbol".into(), Value::Null);
        }
        *self.job.lock().unwrap() = None;
    }
    async fn from_alpaca(&self, job: &Arc<AtomicBool>, symbol: &str, from: &str, to: &str, interval: &str) -> Result<f64, ApiErr> {
        let store = self.store.clone();
        let alpaca = self.alpaca.clone();
        let (sym, iv) = (symbol.to_string(), interval.to_string());
        let on_bars: OnBars = Arc::new(move |bars: Vec<Value>| {
            let (store, alpaca, sym, iv) = (store.clone(), alpaca.clone(), sym.clone(), iv.clone());
            Box::pin(async move {
                if iv == "1m" {
                    store.merge(json!({"symbol": sym, "interval": "1m", "adjusted": true, "skipAdjustCheck": true}), json!({"candles": alpaca.to_candles(&Value::Array(bars))})).await?;
                } else {
                    let rows = penny_core::alpaca_history::rollup_rows(&Value::Array(bars)).map_err(|e| ApiErr::new(e.to_string()))?;
                    store.merge_rollup_bars(json!({"symbol": sym, "adjusted": true, "writer": "alpaca"}), rows).await?;
                }
                Ok(())
            })
        });
        let j = job.clone();
        self.alpaca.fetch_range(symbol, if interval == "1m" { "1Min" } else { "30Min" }, from, to, on_bars, Arc::new(move || j.load(Ordering::SeqCst))).await
    }
    /// Toss serves 1-minute pages newest first; the store merges them (and builds the 30-minute bars) on its own.
    async fn from_toss(&self, job: &Arc<AtomicBool>, symbol: &str, from: &str, to: &str) -> Result<f64, ApiErr> {
        let mut before = to.to_string();
        let mut rows = 0.0;
        for _ in 0..2000 {
            if job.load(Ordering::SeqCst) {
                break;
            }
            let r = (self.toss_candles)(json!({"symbol": symbol, "interval": "1m", "count": 200, "before": before, "adjusted": true, "background": true, "requirePersist": true})).await?;
            let c = r.get("candles").and_then(|c| c.as_array()).cloned().unwrap_or_default();
            rows += c.len() as f64;
            let mut oldest = c.first().and_then(|x| x.get("timestamp")).filter(|v| super::hub_common::truthy(Some(v))).cloned().unwrap_or(json!(before));
            for x in &c {
                if let (Some(a), Some(b)) = (x.get("timestamp").and_then(|v| v.as_str()), oldest.as_str()) {
                    if a < b {
                        oldest = json!(a);
                    }
                }
            }
            let next = r.get("nextBefore").filter(|v| super::hub_common::truthy(Some(v)));
            if c.is_empty() || next.is_none() || parse_v(Some(&oldest)) <= parse_date(from) || parse_v(next) >= parse_date(&before) {
                break;
            }
            before = crate::jsutil::js_string(next.unwrap());
        }
        Ok(rows)
    }
}
