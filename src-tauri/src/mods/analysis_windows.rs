//! Port of `analysis-windows.cjs`: `analysis:open` ({kind:'backtest'} selects the main window's backtest tab; {kind:'help'}
//! opens the help chat window, one per opener, frameless, renderer/help-chat.html) and `analysis:source` (the child window
//! reads / applies the opener's `window.backtestUI`). Same `{ok,data}` envelopes and texts; a null argument of
//! `analysis:open` rejects with the same TypeError text (the JS destructures it in the parameter list).
use super::win_common as wc;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Default)]
struct St {
    /// child window -> opener window
    owners: HashMap<u64, u64>,
    /// "<opener>:<kind>" -> child window
    windows: HashMap<String, u64>,
}
fn st() -> &'static Mutex<St> {
    static S: OnceLock<Mutex<St>> = OnceLock::new();
    S.get_or_init(Default::default)
}
fn t(k: &str) -> String {
    wc::l(k)
}

async fn open(ctx: &Arc<Ctx>, sender: u64, kind: &Value) -> Result<Option<Value>, String> {
    let kind = match kind.as_str() {
        Some(k @ ("backtest" | "help")) => k.to_string(),
        _ => return Err(t("en103.main.anawin.kind")),
    };
    if kind == "backtest" {
        wc::eval(ctx, sender, "window.desk.selectTab('backtest')").await?;
        return Ok(Some(json!({"ok": true})));
    }
    let key = format!("{sender}:{kind}");
    let existing = st().lock().unwrap().windows.get(&key).copied();
    if let Some(w) = existing.filter(|w| wc::alive(ctx, *w)) {
        wc::show(ctx, w);
        wc::focus(ctx, w);
        return Ok(Some(json!({"ok": true})));
    }
    let id = wc::alloc_id();
    let help = kind == "help";
    let o = wc::obj(vec![
        ("width", json!(1200)),
        ("height", json!(850)),
        ("minWidth", json!(700)),
        ("minHeight", json!(550)),
        ("title", json!(t(if help { "en103.main.anawin.help" } else { "en103.main.anawin.bt" }))),
        ("backgroundColor", json!("#141414")),
    ]);
    let mut o = wc::spread(o, &super::frameless::options("#141414"));
    o.insert("icon".into(), json!("assets/app.ico"));
    o.insert("webPreferences".into(), json!({"preload": "preload.cjs", "contextIsolation": true, "nodeIntegration": false, "sandbox": true}));
    wc::create(ctx, id, &serde_json::Value::Object(o), json!({"popups": false}));
    super::frameless::attach(ctx, id, "#141414");
    {
        let mut g = st().lock().unwrap();
        g.owners.insert(id, sender);
        g.windows.insert(key.clone(), id);
    }
    wc::on(id, "closed", move |_| {
        let mut g = st().lock().unwrap();
        g.owners.remove(&id);
        if g.windows.get(&key) == Some(&id) {
            g.windows.remove(&key);
        }
    });
    wc::load(ctx, id, if help { "renderer/help-chat.html" } else { "renderer/backtest-window.html" }, &[]).await?;
    Ok(Some(json!({"ok": true})))
}

async fn source(ctx: &Arc<Ctx>, sender: u64, p: &Value) -> Result<Value, String> {
    let root = st().lock().unwrap().owners.get(&sender).copied();
    let Some(root) = root.filter(|r| wc::alive(ctx, *r)) else { return Err(t("en103.main.anawin.reopen")) };
    if p.is_null() {
        return Err("Cannot read properties of null (reading 'apply')".into());
    }
    let apply = wc::truthy(wc::field(p, "apply"));
    let method = if apply { "apply" } else { "snapshot" };
    let arg = if apply { wc::jstr(wc::field(p, "payload")) } else { wc::jstr(Some(p)) };
    let data = wc::eval(ctx, root, &format!("window.backtestUI.{method}({arg})")).await?;
    Ok(json!({"ok": true, "data": crate::ipc::wrap(data)}))
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    r.handle("analysis:open", |c| async move {
        let a = wc::arg(&c, 0);
        if a.as_ref().is_some_and(|v| v.is_null()) {
            return Err(crate::ipc::err("Cannot read properties of null (reading 'kind')"));
        }
        let kind = a.as_ref().and_then(|v| wc::field(v, "kind")).cloned().unwrap_or_else(|| json!("backtest"));
        Ok(match open(&c.ctx, c.win, &kind).await {
            Ok(Some(v)) => v,
            Ok(None) => json!({"ok": true}),
            Err(m) => json!({"ok": false, "error": {"message": m}}),
        })
    });
    r.handle("analysis:source", |c| async move {
        let p = wc::arg(&c, 0).unwrap_or_else(|| json!({}));
        Ok(source(&c.ctx, c.win, &p).await.unwrap_or_else(|m| json!({"ok": false, "error": {"message": m}})))
    });
}
