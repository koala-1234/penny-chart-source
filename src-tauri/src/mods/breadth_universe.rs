//! Port of the `breadth-universe.cjs` glue (`rust-host/proxy/breadth-universe.cjs`; wired by toss-backend.cjs with
//! cacheDir = userData and market-data's latestDaily): `market:breadth`. The per-session counting is
//! `penny_core::breadth_universe::Counter`; here: reading each member's stored bars one at a time with the 40 ms pause,
//! no count in the first minute after start (host uptime), the weekly full / daily recent rebuild rules, the shared
//! job per universe and the cache file userData/breadth-universe-v1.json.
//! STAGE10-TODO(market-data): the reader (`latestDaily`) is installed with `set_read_daily` when market-data moves to the
//! host; until then every read fails like a throwing readDaily (SPY's read failing makes the build fail, as in the JS).
//! Contract tests use `PENNY_TEST_DAILY_DIR` (see sctr_universe::file_reader).
use super::market_common::{arg, now_ms, truthy, write_replace};
use super::sctr_universe::{candles_of, day_in, file_reader, ReadDaily};
use crate::ipc::{Ctx, Router};
use penny_core::breadth_universe as core;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

const CALENDAR: &str = "SPY";
const CACHE_VERSION: i64 = 2;
const YEAR: usize = 252;
const FULL_LIMIT: usize = YEAR * 2;
const RECENT_LIMIT: usize = YEAR + 60;
const RECENT_DAYS: usize = 25;
const FULL_EVERY: f64 = 7.0 * 86_400_000.0;
const YIELD_MS: u64 = 40;
const START_DELAY_MS: f64 = 60000.0;

static READER: RwLock<Option<ReadDaily>> = RwLock::new(None);
/// Installs the stored-daily-bars reader (market-data latestDaily) for the breadth count.
pub fn set_read_daily(f: ReadDaily) {
    *READER.write().unwrap() = Some(f);
}
async fn read_daily(symbol: &str, limit: usize) -> Result<Value, String> {
    let r = READER.read().unwrap().clone().or_else(|| std::env::var_os("PENNY_TEST_DAILY_DIR").filter(|s| !s.is_empty()).map(|d| file_reader(PathBuf::from(d))));
    match r {
        Some(f) => f(symbol.to_string(), limit).await,
        // STAGE10-TODO(market-data)
        None => Err("readDaily: market-data is not in the host yet".into()),
    }
}
fn ny_day(ms: f64) -> String {
    day_in(ms, "America/New_York")
}
fn symbol_ok(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=20).contains(&b.len()) && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}
fn pack_ids(universe: &str) -> Option<&'static [&'static str]> {
    match universe {
        "sp1500" => Some(&["sp500", "sp400", "sp600"]),
        "sp500" => Some(&["sp500"]),
        _ => None,
    }
}

struct Breadth {
    packs: Value,
    file: PathBuf,
    dir: PathBuf,
    memory: Mutex<HashMap<String, Value>>,
    disk: Mutex<Option<Map<String, Value>>>,
    pending: Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<Result<Value, String>>>>>,
}
static SVC: OnceLock<Arc<Breadth>> = OnceLock::new();

impl Breadth {
    fn symbols_for(&self, universe: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for id in pack_ids(universe).unwrap_or(&[]) {
            let list = self.packs.as_array().and_then(|a| a.iter().find(|p| p.get("id").and_then(|i| i.as_str()) == Some(id))).and_then(|p| p.get("symbols")).and_then(|s| s.as_array()).cloned().unwrap_or_default();
            for s in list {
                let u = crate::jsutil::js_string(&s).to_uppercase();
                if symbol_ok(&u) && !out.contains(&u) {
                    out.push(u);
                }
            }
        }
        out
    }
    fn load_disk(&self) -> Map<String, Value> {
        let mut d = self.disk.lock().unwrap();
        if d.is_none() {
            let mut m = Map::new();
            if let Some(v) = super::market_common::read_json(&self.file) {
                if v.get("version").and_then(|x| x.as_f64()) == Some(CACHE_VERSION as f64) {
                    if let Some(Value::Object(u)) = v.get("universes").filter(|u| truthy(u)) {
                        m = u.clone();
                    }
                }
            }
            *d = Some(m);
        }
        d.clone().unwrap_or_default()
    }
    fn save_disk(&self) {
        let d = self.disk.lock().unwrap().clone().unwrap_or_default();
        let _ = std::fs::create_dir_all(&self.dir);
        let text = core::to_text(&json!({"version": CACHE_VERSION, "universes": d}));
        if let Err(e) = write_replace(&self.file, text.as_bytes()) {
            crate::host::log(&format!("breadth cache: {e}"));
        }
    }
    async fn count(&self, universe: &str, limit: usize, from_day: Option<&str>) -> Result<Value, String> {
        let spy = read_daily(CALENDAR, limit).await?;
        let mut counter = core::Counter::new(&candles_of(&spy), from_day);
        let members = self.symbols_for(universe);
        for s in &members {
            let list = read_daily(s, limit).await.ok().map(|r| candles_of(&r)).unwrap_or(Value::Null);
            counter.add(s, &list);
            tokio::time::sleep(std::time::Duration::from_millis(YIELD_MS)).await;
        }
        Ok(counter.finish(members.len()))
    }
    async fn build(&self, universe: &str, old: Option<Value>) -> Result<Value, String> {
        let wait = START_DELAY_MS - crate::host::uptime_ms() as f64;
        if wait > 0.0 {
            tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
        }
        let days_of = |v: &Value| v.get("days").and_then(|d| d.as_array()).cloned().unwrap_or_default();
        let full = match &old {
            None => true,
            Some(o) => !truthy(o.get("fullAt").unwrap_or(&Value::Null)) || now_ms() - o["fullAt"].as_f64().unwrap_or(f64::NAN) >= FULL_EVERY || days_of(o).is_empty(),
        };
        if full {
            let r = self.count(universe, FULL_LIMIT, None).await?;
            let rd = days_of(&r);
            let first = rd.first().and_then(|d| d.get(0)).and_then(|x| x.as_str()).map(String::from);
            let mut days: Vec<Value> = old.as_ref().map(days_of).unwrap_or_default().into_iter().filter(|x| first.as_deref().is_some_and(|f| x.get(0).and_then(|d| d.as_str()).is_some_and(|d| d < f))).collect();
            days.extend(rd);
            let now = now_ms() as i64;
            return Ok(json!({"universe": universe, "day": ny_day(now_ms()), "fullAt": now, "builtAt": now, "members": r["members"], "read": r["read"], "coverage": r["coverage"], "days": days}));
        }
        let o = old.unwrap_or(Value::Null);
        let od = days_of(&o);
        let from = od.len().checked_sub(RECENT_DAYS).and_then(|i| od.get(i)).and_then(|d| d.get(0)).filter(|x| truthy(x)).map(crate::jsutil::js_string);
        let r = self.count(universe, RECENT_LIMIT, from.as_deref()).await?;
        let mut days: Vec<Value> = od.into_iter().filter(|x| from.as_deref().is_none_or(|f| x.get(0).and_then(|d| d.as_str()).is_some_and(|d| d < f))).collect();
        days.extend(days_of(&r));
        let mut m = o.as_object().cloned().unwrap_or_default();
        m.insert("day".into(), json!(ny_day(now_ms())));
        m.insert("builtAt".into(), json!(now_ms() as i64));
        m.insert("read".into(), r["read"].clone());
        m.insert("coverage".into(), r["coverage"].clone());
        m.insert("days".into(), Value::Array(days));
        Ok(Value::Object(m))
    }
    async fn series(self: &Arc<Self>, universe: &str) -> Result<Value, String> {
        if pack_ids(universe).is_none() {
            return Err(format!("breadth: unknown universe {universe}"));
        }
        let today = ny_day(now_ms());
        let fresh = |v: &Value| v.get("day").and_then(|d| d.as_str()) == Some(today.as_str()) && truthy(v.get("coverage").unwrap_or(&Value::Null));
        let mem = self.memory.lock().unwrap().get(universe).cloned();
        if let Some(m) = mem.as_ref().filter(|m| fresh(m)) {
            return Ok(m.clone());
        }
        let saved = self.load_disk().get(universe).cloned();
        if let Some(s) = saved.as_ref().filter(|s| fresh(s)) {
            self.memory.lock().unwrap().insert(universe.to_string(), s.clone());
            return Ok(s.clone());
        }
        let mut rx = {
            let mut p = self.pending.lock().unwrap();
            match p.get(universe) {
                Some(rx) => rx.clone(),
                None => {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    p.insert(universe.to_string(), rx.clone());
                    let (me, u, old) = (self.clone(), universe.to_string(), mem.or(saved));
                    tokio::spawn(async move {
                        let r = me.build(&u, old).await;
                        if let Ok(v) = &r {
                            me.memory.lock().unwrap().insert(u.clone(), v.clone());
                            me.load_disk();
                            if let Some(d) = me.disk.lock().unwrap().as_mut() {
                                d.insert(u.clone(), v.clone());
                            }
                            me.save_disk();
                        }
                        me.pending.lock().unwrap().remove(&u);
                        let _ = tx.send(Some(r));
                    });
                    rx
                }
            }
        };
        let r = rx.wait_for(|v| v.is_some()).await.map_err(|e| e.to_string())?.clone();
        r.unwrap_or_else(|| Err("breadth: build stopped".into()))
    }
    async fn get(self: &Arc<Self>, universe: &str) -> Result<Value, String> {
        let r = self.series(universe).await?;
        let days = r.get("days").cloned().unwrap_or(json!([]));
        let as_of = days.as_array().and_then(|d| d.last()).and_then(|d| d.get(0)).filter(|x| truthy(x)).cloned().unwrap_or(Value::Null);
        let or_null = |k: &str| r.get(k).filter(|v| truthy(v)).cloned().unwrap_or(Value::Null);
        Ok(json!({"universe": r.get("universe"), "members": r.get("members"), "read": r.get("read"), "asOf": as_of, "builtAt": or_null("builtAt"), "fullAt": or_null("fullAt"), "coverage": or_null("coverage"), "days": days}))
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let _ = crate::host::uptime_ms();
    let packs = std::fs::read(ctx.root.join("history-packs.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(json!([]));
    let svc = SVC
        .get_or_init(|| {
            Arc::new(Breadth { packs, file: ctx.user_data.join("breadth-universe-v1.json"), dir: ctx.user_data.clone(), memory: Mutex::default(), disk: Mutex::new(None), pending: Mutex::default() })
        })
        .clone();
    r.handle("market:breadth", move |c| {
        let svc = svc.clone();
        async move {
            // service.get(payload?.universe) with the default 'sp1500', then String(universe||'sp1500')
            let p = arg(&c, 0);
            let u = p.get("universe").cloned().unwrap_or(Value::Null);
            let universe = if p.get("universe").is_none() || !truthy(&u) { "sp1500".to_string() } else { crate::jsutil::js_string(&u) };
            Ok(match svc.get(&universe).await {
                Ok(v) => super::market_common::ok(v),
                Err(e) => json!({"ok": false, "error": {"message": e, "status": 0}}),
            })
        }
    });
}
