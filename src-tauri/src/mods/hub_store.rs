//! `CandleStore` (the store calls of the download workers) over `history_store::Store`, plus the JS `minuteHolds` Set and
//! `minuteLease` Map that toss-backend/HistoryCoverage keep on the store object.
use super::history_store::{CompactOpts, Store};
use super::hub_common::{ApiErr, BoxFut, CandleStore};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub struct HubStore {
    pub store: Arc<Store>,
    holds: Arc<Mutex<HashSet<String>>>,
    lease: Arc<Mutex<HashMap<String, f64>>>,
}

impl HubStore {
    pub fn new(store: Arc<Store>) -> Arc<HubStore> {
        let holds: Arc<Mutex<HashSet<String>>> = Arc::default();
        let lease: Arc<Mutex<HashMap<String, f64>>> = Arc::default();
        let h = holds.clone();
        store.set_minute_holds(Some(Arc::new(move |s: &str| h.lock().unwrap().contains(s))));
        let l = lease.clone();
        store.set_minute_lease(Some(Arc::new(move |s: &str| l.lock().unwrap().get(s).copied())));
        Arc::new(HubStore { store, holds, lease })
    }
}

fn e(s: String) -> ApiErr {
    ApiErr::new(s)
}

impl CandleStore for HubStore {
    fn dir(&self) -> std::path::PathBuf {
        self.store.dir.clone()
    }
    fn forget(&self, key: &str) {
        self.store.forget(key)
    }
    fn read(&self, req: Value) -> BoxFut<Result<Value, ApiErr>> {
        let s = self.store.clone();
        Box::pin(async move { s.read(&req).await.map_err(e) })
    }
    fn merge(&self, req: Value, data: Value) -> BoxFut<Result<Value, ApiErr>> {
        let s = self.store.clone();
        Box::pin(async move { s.merge(&req, &data).await.map_err(e) })
    }
    fn merge_rollup_bars(&self, req: Value, rows: Value) -> BoxFut<Result<Value, ApiErr>> {
        let s = self.store.clone();
        Box::pin(async move { s.merge_rollup_bars(&req, &rows).await.map_err(e) })
    }
    fn writer_edge(&self, symbol: &str, writer: &str, interval: &str) -> BoxFut<Result<Option<f64>, ApiErr>> {
        let (s, a, b, c) = (self.store.clone(), symbol.to_string(), writer.to_string(), interval.to_string());
        Box::pin(async move { Ok(s.writer_edge(&a, &b, &c, true).await) })
    }
    fn read_rollup(&self, req: Value) -> BoxFut<Result<Value, ApiErr>> {
        let s = self.store.clone();
        Box::pin(async move { s.read_rollup(&req).await.map_err(e) })
    }
    fn roll_index(&self, key: &str) -> BoxFut<Result<Value, ApiErr>> {
        let v = self.store.roll_index(key).map_err(e);
        Box::pin(async move { v })
    }
    fn roll_key(&self, symbol: &str) -> String {
        self.store.roll_key(symbol, true)
    }
    fn add_pin(&self, req: Value) -> BoxFut<Result<Value, ApiErr>> {
        let s = self.store.clone();
        let g = |k: &str| req.get(k).map(crate::jsutil::js_string).unwrap_or_else(|| "undefined".into());
        let (a, b, c, d) = (g("symbol"), g("kind"), g("from"), g("to"));
        Box::pin(async move { s.add_pin(&a, &b, &c, &d).await.map_err(e) })
    }
    fn flush_rollups(&self) -> BoxFut<Result<(), ApiErr>> {
        let s = self.store.clone();
        Box::pin(async move { s.flush_rollups().await.map_err(e) })
    }
    fn compact_minutes(&self, symbols: Vec<String>) -> BoxFut<Result<Value, ApiErr>> {
        let s = self.store.clone();
        Box::pin(async move { s.compact_minutes(CompactOpts { symbols: Some(symbols), ..Default::default() }).await.map_err(e) })
    }
    fn hold_minutes(&self, symbol: &str, on: bool) {
        let mut h = self.holds.lock().unwrap();
        if on {
            h.insert(symbol.into());
        } else {
            h.remove(symbol);
        }
    }
    fn lease_minutes(&self, symbol: &str, until: Option<f64>) {
        let mut l = self.lease.lock().unwrap();
        match until {
            Some(u) => {
                l.insert(symbol.into(), u);
            }
            None => {
                l.remove(symbol);
            }
        }
    }
}
