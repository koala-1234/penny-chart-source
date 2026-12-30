//! Contract-harness-only channels (`--ipc-harness`, no AppHandle) for the 10.3 data-hub classes that have no IPC of their own
//! (`HistoryDownload`, ...). The fake request / store / ensure hooks follow the same script as
//! `rust-host/tests/contract-s10-hub.cjs` so the original JS class and the Rust port see identical inputs.
use super::history_download::{EnsureOpts, HistoryDownload, Hooks};
use super::hub_common::{iso, parse_v, ApiErr, BoxFut};
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct Hd {
    hd: Arc<HistoryDownload>,
    cred: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<Value>>>,
}
static HD: Mutex<Option<Arc<Hd>>> = Mutex::new(None);

fn step_of(interval: &str) -> f64 {
    if interval == "1d" {
        86400000.0
    } else {
        60000.0
    }
}
/// fake API page: `count` bars ending before `before`, down to `floor[symbol]` (ms); scripted failures by call number
fn fake_request(cfg: &Value, calls: &Mutex<std::collections::HashMap<String, u64>>, req: &Value) -> Result<Value, ApiErr> {
    let sym = req["symbol"].as_str().unwrap_or("").to_string();
    let iv = req["interval"].as_str().unwrap_or("").to_string();
    let id = format!("{sym}|{iv}");
    let n = {
        let mut c = calls.lock().unwrap();
        let e = c.entry(id.clone()).or_insert(0);
        *e += 1;
        *e
    };
    if let Some(f) = cfg["fail"][&id].as_array().and_then(|a| a.iter().find(|x| x[0].as_u64() == Some(n))) {
        return Err(ApiErr { message: f[2].as_str().unwrap_or("").into(), status: f[1].as_f64().unwrap_or(0.0), fatal: f[3]["fatal"].as_bool().unwrap_or(false), token_replaced: f[3]["tokenReplaced"].as_bool().unwrap_or(false), payload: Value::Null });
    }
    let mut out = serde_json::Map::new();
    if cfg["reset"][&id].as_u64() == Some(n) {
        out.insert("historyReset".into(), json!(true));
    }
    if let Some(rev) = cfg["revision"][&sym].as_f64() {
        out.insert("historyRevision".into(), json!(rev as i64));
    }
    if cfg["issues"][&id].as_u64() == Some(n) {
        out.insert("dataIssues".into(), json!(3));
        out.insert("newDataIssues".into(), json!(2));
    }
    if cfg["writeFail"][&id].as_u64() == Some(n) {
        out.insert("cacheWriteFailed".into(), json!(true));
    }
    let step = step_of(&iv);
    let floor = cfg["floor"][&id].as_f64().unwrap_or(0.0);
    let end = match req.get("before").and_then(|b| b.as_str()) {
        Some(b) => parse_v(Some(&json!(b))),
        None => cfg["now"].as_f64().unwrap_or(0.0),
    };
    let count = req["count"].as_f64().unwrap_or(200.0) as i64;
    let mut candles = vec![];
    let skip = cfg["jump"][&id].as_u64() == Some(n);
    for i in 0..count {
        let mut t = (end / step).floor() * step - step * (i as f64 + 1.0);
        if skip {
            t -= 30.0 * 86400000.0;
        }
        if t < floor {
            break;
        }
        candles.push(json!({"timestamp": iso(t), "openPrice": "1", "highPrice": "2", "lowPrice": "0.5", "closePrice": "1.5", "volume": "10"}));
    }
    candles.reverse();
    let next = if candles.is_empty() { Value::Null } else { candles[0]["timestamp"].clone() };
    out.insert("candles".into(), Value::Array(candles));
    out.insert("nextBefore".into(), next);
    Ok(Value::Object(out))
}
fn fake_stored(cfg: &Value, req: &Value) -> Value {
    let sym = req["symbol"].as_str().unwrap_or("");
    let iv = req["interval"].as_str().unwrap_or("");
    let id = format!("{sym}|{iv}");
    let Some(range) = cfg["stored"].get(&id) else { return json!({"candles": [], "revision": 1}) };
    let (from, to) = (range[0].as_f64().unwrap_or(0.0), range[1].as_f64().unwrap_or(0.0));
    let step = step_of(iv);
    let end = req.get("before").map(|b| parse_v(Some(b))).filter(|x| x.is_finite()).unwrap_or(to + step).min(to + step);
    let mut candles = vec![];
    let mut t = (end / step).ceil() * step - step;
    while t >= from && candles.len() < 200 {
        if t < end {
            candles.push(json!({"timestamp": iso(t)}));
        }
        t -= step;
    }
    candles.reverse();
    json!({"candles": candles, "revision": cfg["storedRevision"].as_f64().map(|x| x as i64).unwrap_or(1)})
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() {
        return;
    }
    r.handle("__test:hub:hd-new", |c| async move {
        let cfg = c.arg(0).clone();
        let cfg = Arc::new(cfg);
        let cred = Arc::new(AtomicBool::new(cfg["credentials"].as_bool().unwrap_or(true)));
        let log = Arc::new(Mutex::new(vec![]));
        let calls = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let now = cfg["now"].as_f64().unwrap_or(0.0);
        let (c1, l1, k1) = (cfg.clone(), log.clone(), calls.clone());
        let request: super::history_download::ReqFn = Arc::new(move |req: Value| {
            let (c1, l1, k1) = (c1.clone(), l1.clone(), k1.clone());
            Box::pin(async move {
                l1.lock().unwrap().push(json!(["request", req.clone()]));
                fake_request(&c1, &k1, &req)
            }) as BoxFut<Result<Value, ApiErr>>
        });
        let cr = cred.clone();
        let c2 = cfg.clone();
        let l2 = log.clone();
        let stored: Option<super::history_download::ReqFn> = cfg["useStored"].as_bool().unwrap_or(false).then(|| {
            Arc::new(move |req: Value| {
                let (c2, l2) = (c2.clone(), l2.clone());
                Box::pin(async move {
                    l2.lock().unwrap().push(json!(["stored", req.clone()]));
                    Ok(fake_stored(&c2, &req))
                }) as BoxFut<Result<Value, ApiErr>>
            }) as super::history_download::ReqFn
        });
        let c3 = cfg.clone();
        let has_stored: Option<super::history_download::HasStoredFn> = cfg["hasStored"].as_array().map(|_| {
            Arc::new(move |t: Value| {
                let c3 = c3.clone();
                Box::pin(async move { Ok(c3["hasStored"].as_array().unwrap().iter().any(|s| s == &t["symbol"])) }) as BoxFut<Result<bool, ApiErr>>
            }) as super::history_download::HasStoredFn
        });
        let c4 = cfg.clone();
        let l4 = log.clone();
        let ensure: Option<super::history_download::EnsureFn> = cfg["ensure"].is_object().then(|| {
            Arc::new(move |req: Value, opts: EnsureOpts| {
                let (c4, l4) = (c4.clone(), l4.clone());
                Box::pin(async move {
                    l4.lock().unwrap().push(json!(["ensure", req.clone()]));
                    let e = &c4["ensure"][req["symbol"].as_str().unwrap_or("")];
                    if let Some(m) = e.get("error").and_then(|m| m.as_str()) {
                        return Err(ApiErr::status(m, e["status"].as_f64().unwrap_or(0.0)));
                    }
                    for rows in e["pages"].as_array().cloned().unwrap_or_default() {
                        if let Some(f) = &opts.on_page {
                            f(rows.as_f64().unwrap_or(0.0));
                        }
                    }
                    let _ = (opts.cancelled)();
                    Ok(e.get("result").cloned().unwrap_or(json!({"requests": [], "added": 0, "remaining": 0})))
                }) as BoxFut<Result<Value, ApiErr>>
            }) as super::history_download::EnsureFn
        });
        let hooks = Hooks {
            request,
            has_credentials: Arc::new(move || cr.load(Ordering::SeqCst)),
            stored,
            has_stored,
            ensure,
            sleep: Arc::new(|_ms| Box::pin(async { tokio::task::yield_now().await })),
            now: Arc::new(move || now),
        };
        let file = cfg["file"].as_str().map(std::path::PathBuf::from);
        match HistoryDownload::new(file, hooks) {
            Ok(hd) => {
                if let Some(list) = cfg["skipMinute"].as_array().cloned() {
                    *hd.skip_minute.lock().unwrap() = Some(Arc::new(move |t: &serde_json::Map<String, Value>| list.iter().any(|s| Some(s) == t.get("symbol"))));
                }
                *HD.lock().unwrap() = Some(Arc::new(Hd { hd, cred, log }));
                Ok(json!({"ok": true}))
            }
            Err(e) => Ok(json!({"ok": false, "error": e})),
        }
    });
    r.handle("__test:hub:hd-call", |c| async move {
        let Some(h) = HD.lock().unwrap().clone() else { return Ok(json!({"ok": false, "error": "no instance"})) };
        let m = c.arg(0).as_str().unwrap_or("").to_string();
        let a = c.arg(1).clone();
        let r: Result<Value, String> = match m.as_str() {
            "start" => h.hd.start(&a),
            "update" => h.hd.update(&a),
            "setPriority" => {
                h.hd.set_priority(&a);
                Ok(json!(h.hd.priority_size()))
            }
            "repairMissing" => Ok(json!(h.hd.repair_missing().await)),
            "scheduleDailyRefresh" => Ok(json!(h.hd.schedule_daily_refresh(&a.as_array().map(|x| x.iter().filter_map(|s| s.as_str().map(String::from)).collect::<Vec<_>>()).unwrap_or_default()))),
            "resume" => h.hd.resume(),
            "pause" => Ok(h.hd.pause(a.as_bool().unwrap_or(true))),
            "waitStopped" => {
                h.hd.wait_stopped().await;
                Ok(Value::Null)
            }
            "topUpDaily" => h.hd.top_up_daily().map(|n| json!(n)),
            "invalidate" => {
                h.hd.invalidate(a[0].as_str().unwrap_or(""), a[1].as_str().unwrap_or(""), a[2].clone(), a[3].as_bool().unwrap_or(false));
                Ok(Value::Null)
            }
            "reset" => h.hd.reset(),
            "snapshot" => Ok(h.hd.snapshot()),
            "state" => Ok(Value::Object(h.hd.state())),
            "credentials" => {
                h.cred.store(a.as_bool().unwrap_or(false), Ordering::SeqCst);
                Ok(Value::Null)
            }
            "log" => Ok(Value::Array(h.log.lock().unwrap().clone())),
            _ => Err(format!("unknown {m}")),
        };
        Ok(match r {
            Ok(v) => json!({"ok": true, "value": super::hub_common::for_ipc(v)}),
            Err(e) => json!({"ok": false, "error": e}),
        })
    });
}
