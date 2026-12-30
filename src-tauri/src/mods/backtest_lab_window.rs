//! Port of `backtest-lab-window.cjs`: the backtest lab window (frameless, preload backtest-lab-preload.cjs,
//! renderer/backtest-lab.html) and `backtest-lab:open|context|chart` (`{ok,data}`; only the lab window may call context /
//! chart). A preset (indicator / symbols / label / a finished result) is cleaned like the JS and handed over once through
//! `backtest-lab:context`, or sent as `backtest-lab:apply` to an open window. [`open`] for other modules;
//! `PENNY_BACKTEST_LAB=1` opens it 1.5 s after the main window loaded (real app only).
use super::win_common as wc;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

static WIN: Mutex<Option<u64>> = Mutex::new(None);
static PRESET: Mutex<Option<Value>> = Mutex::new(None);
fn win(ctx: &Ctx) -> Option<u64> {
    let w = *WIN.lock().unwrap();
    w.filter(|w| wc::alive(ctx, *w))
}
fn t(k: &str) -> String {
    wc::l(k)
}

fn chars_ok(s: &str, min: usize, max: usize, ok: impl Fn(char) -> bool) -> bool {
    let n = s.chars().count();
    (min..=max).contains(&n) && s.chars().all(ok)
}
/// `clean(p)`
pub fn clean(p: Option<&Value>) -> Option<Value> {
    let p = p.filter(|p| p.is_object() || p.is_array())?;
    let mut o = Map::new();
    if let Some(Value::String(ind)) = wc::field(p, "indicator") {
        let ok = ["builtin:", "script:", "lab:"].iter().any(|pre| {
            ind.strip_prefix(pre).is_some_and(|rest| chars_ok(rest, 1, 80, |c| c.is_ascii_alphanumeric() || "_.-:".contains(c)))
        });
        if ok {
            o.insert("indicator".into(), json!(ind));
        }
    }
    if let Some(Value::Array(a)) = wc::field(p, "symbols") {
        let v: Vec<Value> = a
            .iter()
            .map(crate::jsutil::js_string)
            .filter(|s| chars_ok(s, 1, 24, |c| c.is_ascii_alphanumeric() || c == '.' || c == '-'))
            .take(3000)
            .map(Value::String)
            .collect();
        o.insert("symbols".into(), Value::Array(v));
    }
    if wc::truthy(wc::field(p, "label")) {
        o.insert("label".into(), json!(crate::jsutil::slice16(&crate::jsutil::js_string(wc::field(p, "label").unwrap()), 40)));
    }
    if let Some(r) = wc::field(p, "result").filter(|r| (r.is_object() || r.is_array()) && wc::field(r, "rows").is_some_and(|x| x.is_array())) {
        o.insert("result".into(), r.clone());
    }
    (!o.is_empty()).then_some(Value::Object(o))
}

/// `open(p)` -> opened (Err = the page load failed)
pub async fn open(ctx: &Arc<Ctx>, p: Option<&Value>) -> Result<bool, String> {
    let next = clean(p);
    if let Some(w) = win(ctx) {
        if wc::is_minimized(ctx, w) {
            wc::restore(ctx, w);
        }
        wc::show(ctx, w);
        wc::focus(ctx, w);
        if let Some(n) = next {
            wc::send(ctx, w, "backtest-lab:apply", vec![n]);
        }
        return Ok(true);
    }
    *PRESET.lock().unwrap() = next;
    let (ww, wh) = wc::work_area_size(ctx);
    let id = wc::alloc_id();
    let o = wc::obj(vec![
        ("width", json!(1560f64.min(ww))),
        ("height", json!(940f64.min(wh))),
        ("minWidth", json!(980f64.min(ww))),
        ("minHeight", json!(640f64.min(wh))),
        ("title", json!(super::main_locale::t("en103.main.btlab.title", &[("version", ctx.version.clone())]))),
        ("icon", json!(super::app_icon::option(ctx))),
        ("backgroundColor", json!("#141414")),
    ]);
    let mut o = wc::spread(o, &super::frameless::options("#141414"));
    o.insert("show".into(), json!(false));
    o.insert("webPreferences".into(), json!({"preload": "backtest-lab-preload.cjs", "nodeIntegration": false, "contextIsolation": true, "sandbox": true}));
    wc::create(ctx, id, &Value::Object(o), json!({"popups": false}));
    super::frameless::attach(ctx, id, "#141414");
    wc::attach_toss(ctx, id);
    *WIN.lock().unwrap() = Some(id);
    wc::on(id, "closed", move |_| {
        *WIN.lock().unwrap() = None;
    });
    wc::load(ctx, id, "renderer/backtest-lab.html", &[]).await?;
    wc::show(ctx, id);
    wc::focus(ctx, id);
    Ok(true)
}
pub fn window(ctx: &Ctx) -> Option<u64> {
    win(ctx)
}

/// `({names, items:[{symbol,color,market}]})` of the main window's bookmarks (null when that fails)
pub async fn groups(ctx: &Ctx) -> Value {
    if !wc::root_alive(ctx) {
        return Value::Null;
    }
    wc::eval(ctx, wc::root().unwrap_or(0), "({names:window.desk?.getWatch?.().names||{},items:(window.desk?.getWatch?.().items||[]).map(i=>({symbol:i.symbol,color:i.color,market:i.market}))})")
        .await
        .unwrap_or(Value::Null)
}
pub fn all_packs() -> Value {
    Value::Array(super::history_packs::packs().iter().map(|p| json!({"id": p.get("id"), "name": p.get("name"), "asOf": p.get("asOf"), "symbols": p.get("symbols")})).collect())
}

/// `backtest-lab:chart` / `strategy-lab:chart`: the symbol in a new chart tab of the main window.
pub async fn chart(ctx: &Ctx, p: &Value, sym_key: &str, reopen_key: &str) -> Result<Value, String> {
    if p.is_null() {
        return Err(wc::destructure_err("symbol", p));
    }
    let symbol = wc::field(p, "symbol");
    let exchange = wc::field(p, "exchange");
    let s = if wc::truthy(symbol) { crate::jsutil::js_string(symbol.unwrap()) } else { String::new() };
    if !chars_ok(&s, 1, 24, |c| c.is_ascii_digit() || c.is_ascii_uppercase() || c == '.' || c == '-') {
        return Err(t(sym_key));
    }
    if !wc::root_alive(ctx) {
        return Err(t(reopen_key));
    }
    let root = wc::root().unwrap_or(0);
    let mut a = Map::new();
    a.insert("symbol".into(), symbol.cloned().unwrap_or(Value::Null));
    if wc::truthy(exchange) {
        a.insert("exchange".into(), exchange.unwrap().clone());
    }
    wc::eval(ctx, root, &format!("window.desktopUI.newTab().then(()=>window.openChartSymbol({}))", wc::jstr(Some(&Value::Object(a))))).await?;
    if wc::is_minimized(ctx, root) {
        wc::restore(ctx, root);
    }
    wc::show(ctx, root);
    wc::focus(ctx, root);
    Ok(json!({"opened": symbol}))
}

/// `PENNY_BACKTEST_LAB=1` / `PENNY_STRATEGY_LAB=1`: open 1.5 s after the main window's first load.
pub fn dev_open_at_start(ctx: &Arc<Ctx>, env: &str, f: fn(Arc<Ctx>) -> futures_util::future::BoxFuture<'static, ()>) {
    if ctx.app.is_none() || std::env::var(env).as_deref() != Ok("1") {
        return;
    }
    let Some(root) = wc::root() else { return };
    let ctx = ctx.clone();
    wc::once(root, "did-finish-load", move |_| {
        let ctx = ctx.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            f(ctx).await;
        });
    });
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    for name in ["backtest-lab:open", "backtest-lab:context", "backtest-lab:chart"] {
        r.handle(name, move |c| async move {
            let raw = wc::arg(&c, 0);
            let p = match &raw {
                None => json!({}),
                Some(v) if super::ui_common::falsy(v) => json!({}),
                Some(v) => v.clone(),
            };
            let res: Result<Value, String> = if name != "backtest-lab:open" && win(&c.ctx) != Some(c.win) {
                Err(t("en103.main.btlab.window"))
            } else {
                match name {
                    "backtest-lab:open" => open(&c.ctx, Some(&p)).await.map(|b| json!(b)),
                    "backtest-lab:context" => {
                        let packs = all_packs();
                        let groups = groups(&c.ctx).await;
                        let preset = PRESET.lock().unwrap().take();
                        Ok(json!({"packs": packs, "groups": groups, "preset": preset, "version": c.ctx.version}))
                    }
                    _ => chart(&c.ctx, &p, "en103.main.btlab.symbol", "en103.main.btlab.reopen").await,
                }
            };
            Ok(wc::envelope(res.map(Some)))
        });
    }
    // sidecar stand-in: app.openalgoBacktestLab.open(p)
    r.handle("__win:backtest-lab-open", |c| async move { Ok(json!(open(&c.ctx, wc::arg(&c, 0).as_ref()).await.unwrap_or(false))) });
}

/// main.rs / boot: the `PENNY_BACKTEST_LAB=1` development switch (after the main window is known).
pub fn dev_switch(ctx: &Arc<Ctx>) {
    dev_open_at_start(ctx, "PENNY_BACKTEST_LAB", |ctx| {
        Box::pin(async move {
            let _ = open(&ctx, None).await;
        })
    });
}
