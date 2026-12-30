//! Port of `layout-store.cjs` (+ `rust-host/proxy/layout-store.cjs`): `layout:get|save|put|remove|export|import` and the
//! sendSync channel `layout:save-sync`, file `desktop-layout.json`. Checks and writes are `penny_core::layout_store`.
//! `store()` is the createStore object for later Rust callers.
//! Differences: a layout file that is not valid JSON fails `layout:import` with serde's message instead of V8's
//! SyntaxError text; fs error texts are Rust's. The security lock is read through the sidecar (see prefs_common::locked).
use super::main_locale::l;
use super::prefs_common::{arg, fail, locked_blocking, ok, or_empty, read_err, show, Dialog, Kind};
use crate::ipc::{wrap, Ctx, Router};
use penny_core::layout_store::{LayoutError, Store};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();

/// The store registered for userData\desktop-layout.json.
pub fn store() -> &'static Mutex<Store> {
    STORE.get().expect("layout store not registered")
}

fn lerr(e: LayoutError) -> String {
    match e {
        LayoutError::Key(k) => l(k),
        LayoutError::Text(t) => t,
    }
}

fn data() -> Value {
    wrap(store().lock().unwrap().get())
}

async fn export(ctx: &Ctx, win: u64, p: &Value) -> Result<Value, String> {
    let id = p.get("id");
    let (name, text) = store().lock().unwrap().export_item(id).map_err(lerr)?;
    // item.name.replace(/[<>:"/\\|?*]/g,'_')
    let safe: String = name.chars().map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let exts: &[&str] = &["json"];
    let d = Dialog { kind: Kind::Save, title: l("ui.47c73f5081d3"), default_path: Some(format!("{safe}.penny-layout.json")), filter: Some((l("ui.4eb43e3ad542"), exts)) };
    let Some(file) = show(ctx, win, d).await else { return Ok(json!({"cancelled": true})) };
    std::fs::write(&file, text).map_err(|e| e.to_string())?;
    Ok(json!({"cancelled": false}))
}

async fn import(ctx: &Ctx, win: u64) -> Result<Value, String> {
    let exts: &[&str] = &["json"];
    let d = Dialog { kind: Kind::OpenFile, title: l("ui.d43c9ff1f40b"), default_path: None, filter: Some((l("ui.4eb43e3ad542"), exts)) };
    let Some(file) = show(ctx, win, d).await else { return Ok(json!({"cancelled": true})) };
    let meta = std::fs::metadata(&file).map_err(|e| e.to_string())?;
    if meta.len() > 8 * 1024 * 1024 {
        return Err(l("ui.1bc5133b83a2"));
    }
    let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
    let data: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).map_err(|e| e.to_string())?;
    store().lock().unwrap().import_put(data).map_err(lerr)?;
    Ok(json!({"cancelled": false}))
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let file = ctx.user_data.join("desktop-layout.json");
    let _ = STORE.set(Mutex::new(Store::new(&file.to_string_lossy())));
    let env = |res: Result<Value, String>| Ok(match res {
        Ok(v) => ok(v),
        Err(e) => fail(e),
    });
    // get / save / put / remove: fn(p||{})
    r.handle("layout:get", move |_c| async move { env(Ok(data())) });
    r.handle("layout:save", move |c| async move {
        let p = or_empty(arg(&c.args, 0));
        let state = p.get("state").cloned().unwrap_or(Value::Null);
        let r = store().lock().unwrap().save(state).map_err(lerr);
        env(r.map(|_| data()))
    });
    r.handle("layout:put", move |c| async move {
        let p = or_empty(arg(&c.args, 0));
        // put({name,state})
        let mut payload = serde_json::Map::new();
        for k in ["name", "state"] {
            if let Some(v) = p.get(k) {
                payload.insert(k.into(), v.clone());
            }
        }
        let r = store().lock().unwrap().put(Value::Object(payload)).map_err(lerr);
        env(r.map(|_| data()))
    });
    r.handle("layout:remove", move |c| async move {
        let p = or_empty(arg(&c.args, 0));
        let r = store().lock().unwrap().remove(p.get("id")).map_err(lerr);
        env(r.map(|_| data()))
    });
    // export / import: async(event, p={}) -- only undefined becomes {}
    r.handle("layout:export", move |c| async move {
        let p = arg(&c.args, 0).unwrap_or_else(|| json!({}));
        let res = if p.is_null() { Err(read_err(true, "id")) } else { export(&c.ctx, c.win, &p).await };
        env(res)
    });
    r.handle("layout:import", move |c| async move { env(import(&c.ctx, c.win).await) });
    // ipcMain.on('layout:save-sync'): event.returnValue
    r.on_sync("layout:save-sync", |c| {
        let res = (|| {
            if locked_blocking(&c.ctx) {
                return Err(l("ui.e42ef4bafaf6"));
            }
            let p = arg(&c.args, 0);
            let state = match &p {
                None => return Err(read_err(false, "state")),
                Some(Value::Null) => return Err(read_err(true, "state")),
                Some(v) => v.get("state").cloned().unwrap_or(Value::Null),
            };
            store().lock().unwrap().save(state).map_err(lerr)
        })();
        Ok(match res {
            Ok(()) => json!({"ok": true}),
            Err(e) => fail(e),
        })
    });
}
