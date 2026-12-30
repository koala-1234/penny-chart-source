//! Contract-harness-only channels (`--ipc-harness` + PENNY_S10_TEST=1, no AppHandle) for batch 10.6 `journal`:
//! the pure functions of trade-journal.cjs / desk-services.cjs (`__test:jfn`), an OrderService over a scripted fake
//! request / confirmation (`__test:orders`), ai-trading over it (`__test:ai`) and two concurrent journal syncs
//! (`__test:journal-sync2`). The fakes follow rust-host/tests/contract-s10-journal.cjs line by line. Nothing here
//! reaches a network: `request` is the script, never `toss_request`.
use super::ai_trading::Trading;
use super::desk_services::{get, OrderHooks, OrderService};
use super::hub_common::ApiErr;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

/// `wrap` as codec.encode does it: undefined members dropped, undefined array items kept
fn wrap_keep(v: Value) -> Value {
    if crate::ipc::is_undef(&v) {
        return v;
    }
    match v {
        Value::Array(a) => Value::Array(a.into_iter().map(wrap_keep).collect()),
        Value::Object(o) => {
            const TAGS: [&str; 10] = ["$u", "$d", "$n", "$x", "$e", "$m", "$s", "$b", "$o", "$a"];
            let single = o.len() == 1 && o.keys().next().is_some_and(|k| TAGS.contains(&k.as_str()));
            // codec.encode drops undefined members (arrays keep them as undefined)
            let inner: Map<String, Value> = o.into_iter().filter(|(_, x)| !crate::ipc::is_undef(x)).map(|(k, x)| (k, wrap_keep(x))).collect();
            if single {
                json!({"$o": Value::Object(inner)})
            } else {
                Value::Object(inner)
            }
        }
        x => x,
    }
}
fn arg(c: &crate::ipc::Call, i: usize) -> Value {
    super::toss_api::unwrap_keep(c.args.get(i).cloned().unwrap_or_else(crate::ipc::undef))
}
fn res(r: Result<Value, String>) -> Value {
    match r {
        Ok(v) => json!({"ok": true, "value": wrap_keep(v)}),
        Err(e) => json!({"ok": false, "error": e}),
    }
}
fn res_api(r: Result<Value, ApiErr>) -> Value {
    res(r.map_err(|e| e.message))
}

struct Fake {
    settings: Mutex<Value>,
    script: Mutex<Value>,
    confirm: Mutex<Vec<Value>>,
    quotes: Mutex<Value>,
    log: Mutex<Map<String, Value>>,
    uuid: Mutex<u64>,
}
static FAKE: Mutex<Option<Arc<Fake>>> = Mutex::new(None);
static SVC: Mutex<Option<Arc<OrderService>>> = Mutex::new(None);

impl Fake {
    fn push(&self, k: &str, v: Value) {
        let mut l = self.log.lock().unwrap();
        match l.get_mut(k) {
            Some(Value::Array(a)) => a.push(v),
            _ => {
                l.insert(k.into(), json!([v]));
            }
        }
    }
    /// side effects an answer may carry: settings patch / lock
    fn effects(&self, e: &Value) {
        if let Some(Value::Object(p)) = e.get("settings") {
            let mut s = self.settings.lock().unwrap();
            for (k, v) in p {
                s[k] = v.clone();
            }
        }
        if let Some(b) = e.get("lock").and_then(Value::as_bool) {
            super::trade_journal_ipc::set_test_lock(b);
        }
    }
    /// next scripted entry for a key (the last one repeats)
    fn next(script: &Mutex<Value>, key: &str) -> Option<Value> {
        let mut s = script.lock().unwrap();
        let list = s.get_mut(key)?.as_array_mut()?;
        if list.is_empty() {
            return None;
        }
        Some(if list.len() > 1 { list.remove(0) } else { list[0].clone() })
    }
}

async fn answer(f: Arc<Fake>, script: &Mutex<Value>, key: &str) -> Result<Value, ApiErr> {
    let Some(e) = Fake::next(script, key) else { return Err(ApiErr::new(format!("no fake answer for {key}"))) };
    if let Some(ms) = e.get("delay").and_then(Value::as_u64) {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
    f.effects(&e);
    if let Some(err) = e.get("error") {
        return Err(ApiErr { message: err["message"].as_str().unwrap_or("").into(), status: err["status"].as_f64().unwrap_or(0.0), ..Default::default() });
    }
    Ok(e.get("value").cloned().map(super::toss_api::unwrap_keep).unwrap_or_else(crate::ipc::undef))
}

fn build(cfg: &Value) -> Arc<OrderService> {
    let f = Arc::new(Fake {
        settings: Mutex::new(cfg.get("settings").cloned().unwrap_or(json!({}))),
        script: Mutex::new(cfg.get("script").cloned().unwrap_or(json!({}))),
        confirm: Mutex::new(cfg.get("confirm").and_then(Value::as_array).cloned().unwrap_or_default()),
        quotes: Mutex::new(cfg.get("quotes").cloned().unwrap_or(json!({}))),
        log: Mutex::new(Map::new()),
        uuid: Mutex::new(0),
    });
    *FAKE.lock().unwrap() = Some(f.clone());
    let (f1, f2, f3, f4, f5) = (f.clone(), f.clone(), f.clone(), f.clone(), f.clone());
    let orders_on = cfg.get("ordersOn") == Some(&json!(true));
    let svc = OrderService::new(OrderHooks {
        request: Arc::new(move |path, opts| {
            let f = f1.clone();
            Box::pin(async move {
                let mut call = vec![json!(path)];
                if let Some(o) = opts {
                    call.push(o);
                }
                f.push("requests", Value::Array(call));
                answer(f.clone(), &f.script, &path).await
            })
        }),
        settings: Arc::new(move || f2.settings.lock().unwrap().clone()),
        confirm: Arc::new(move |order| {
            let f = f3.clone();
            Box::pin(async move {
                f.push("confirms", order);
                let e = {
                    let mut c = f.confirm.lock().unwrap();
                    if c.is_empty() {
                        json!({"answer": false})
                    } else {
                        c.remove(0)
                    }
                };
                f.effects(&e);
                Ok(e.get("answer").cloned().unwrap_or(json!(false)))
            })
        }),
        audit: Arc::new(|ev, d| super::toss_api::audit(ev, d)),
        orders_off: if orders_on {
            None
        } else {
            Some(Arc::new(move || f4.push("dialogs", json!({"type": "error", "title": "Error", "message": "error", "buttons": ["OK"]}))))
        },
        locked: Arc::new(super::trade_journal_ipc::locked),
        now: Arc::new(super::trade_journal_ipc::now),
        uuid: Arc::new(move || {
            let mut n = f5.uuid.lock().unwrap();
            *n += 1;
            format!("00000000-0000-4000-8000-{:012}", *n)
        }),
    });
    *SVC.lock().unwrap() = Some(svc.clone());
    svc
}

fn trading() -> Arc<Trading> {
    let f = FAKE.lock().unwrap().clone().unwrap();
    let svc = SVC.lock().unwrap().clone().unwrap();
    let (fs, fq) = (f.clone(), f.clone());
    Trading::new(
        Arc::new(move || fs.settings.lock().unwrap().get("ai").cloned().unwrap_or(json!({}))),
        svc,
        Arc::new(move |symbol| {
            let f = fq.clone();
            Box::pin(async move {
                f.push("quotes", json!(symbol));
                answer(f.clone(), &f.quotes, &symbol).await
            })
        }),
    )
}

async fn order_op(op: &str, a: Value, b: Value) -> Value {
    let svc = SVC.lock().unwrap().clone();
    let Some(svc) = svc else { return json!({"ok": false, "error": "no service"}) };
    let opt = |v: &Value| if crate::ipc::is_undef(v) { None } else { Some(v.clone()) };
    match op {
        "accounts" => res_api(svc.accounts().await),
        "orders" => res_api(svc.orders(opt(&a).as_ref(), opt(&b).as_ref()).await),
        "place" => res_api(svc.place(&a, None).await),
        "cancel" => res_api(svc.cancel(&a, None).await),
        "ai" => {
            let t = trading();
            let name = a.as_str().unwrap_or("").to_string();
            match t.tool(&name, &b).await {
                Some(r) => res_api(r),
                None => json!({"ok": false, "error": "not a trading tool"}),
            }
        }
        _ => json!({"ok": false, "error": format!("unknown op {op}")}),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() || !super::sync_common::test_mode() {
        return;
    }
    r.handle("__test:jfn", |c| async move {
        let name = arg(&c, 0);
        let (a, b) = (arg(&c, 1), arg(&c, 2));
        Ok(match name.as_str().unwrap_or("") {
            "validateOrder" => res(super::desk_services::validate_order(&a)),
            "normalize" => res(super::trade_journal::normalize(&a).map(|v| v.unwrap_or(Value::Null))),
            "fromToss" => res(super::trade_journal::from_toss(&a, &b).map(Value::Array)),
            "hash" => res(Ok(json!(super::trade_journal::hash(&a)))),
            "date" => res(Ok(super::trade_journal::date(get(&json!({"v": a}), "v")).map(Value::String).unwrap_or(Value::Null))),
            other => json!({"ok": false, "error": format!("unknown fn {other}")}),
        })
    });
    // [op, ...]: new(cfg) | accounts | orders(seq,status) | place(input) | cancel(input) | ai(tool,args) |
    // both([[op,a,b],[op,a,b]]) (two calls at once) | settings(patch) | log (and clear)
    r.handle("__test:orders", |c| async move {
        let op = arg(&c, 0).as_str().unwrap_or("").to_string();
        let (a, b) = (arg(&c, 1), arg(&c, 2));
        Ok(match op.as_str() {
            "new" => {
                build(&a);
                Value::Null
            }
            "settings" => {
                if let Some(f) = FAKE.lock().unwrap().clone() {
                    f.effects(&json!({"settings": a}));
                }
                Value::Null
            }
            "log" => {
                let f = FAKE.lock().unwrap().clone().unwrap();
                let mut l = f.log.lock().unwrap();
                let out = Value::Object(std::mem::take(&mut *l));
                wrap_keep(out)
            }
            "both" => {
                let calls = a.as_array().cloned().unwrap_or_default();
                let g = |i: usize, j: usize| calls.get(i).and_then(|x| x.get(j)).cloned().unwrap_or_else(crate::ipc::undef);
                let (x, y) = futures_util::future::join(order_op(&js(&g(0, 0)), g(0, 1), g(0, 2)), order_op(&js(&g(1, 0)), g(1, 1), g(1, 2))).await;
                json!([x, y])
            }
            other => order_op(other, a, b).await,
        })
    });
    r.handle("__test:journal-sync2", |c| async move {
        let (a, b) = (arg(&c, 0), arg(&c, 1));
        let env = |r: Result<Value, String>| match r {
            Ok(d) => json!({"ok": true, "data": crate::ipc::wrap(d)}),
            Err(_) => json!({"ok": false, "error": {"message": super::main_locale::l("en103.main.journal.fail")}}),
        };
        let (x, y) = futures_util::future::join(super::trade_journal_ipc::sync(&c.ctx, &a), super::trade_journal_ipc::sync(&c.ctx, &b)).await;
        Ok(json!([env(x), env(y)]))
    });
}
fn js(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}
