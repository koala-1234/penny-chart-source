//! Stage 10 (10.7 "win"): the window layer shared by the window modules (window-manager, analysis / screener / backtest-lab /
//! strategy-lab windows, options-popup, splash, window-style, frameless, fit-window, safe-load, app-icon, takeover).
//! It stands for the Electron `BrowserWindow` / `webContents` / `screen` / `dialog` calls those modules make:
//! - real app: Tauri windows through `wins.rs` (`wins::create` with `owner:"host"`, so their events stay in the host and
//!   reach [`dispatch`] through the `wins::add_listener` hook; window ids come from [`alloc_id`], 1000 up, apart from the
//!   sidecar's own 1, 2, ...);
//! - headless contract harness (`--ipc-harness`): a fake window layer that keeps window state in memory and writes every
//!   mutating call to a log (`__test:win:log`), with scripted `executeJavaScript` answers. rust-host/tests/contract-s10-win.cjs
//!   runs the ORIGINAL JS modules on a JS fake with the same rules and compares the two logs.
//!
//! Log vocabulary (both sides): create {win, options, preload}, load {win, file, query?}, eval {win, code}, insertCSS {win, css},
//! send {win, ch, args}, show/focus/restore/hide/destroy/close/moveTop {win}, setTitle {win, title}, setBounds {win, bounds},
//! setMinimumSize {win, size}, setBackgroundColor {win, color}, setTitleBarOverlay {win, overlay}, dialog {options},
//! attachToss/attachBroker {win}, gpu-set {value, reason}, relaunch, error-record {...}.
//! Real-mode differences from Electron: a page load that fails is only seen as a 30 s timeout (Tauri reports no load
//! errors), `render-process-gone` is handled in wins.rs (`reload_dead_page`), `restore()` un-minimizes and
//! shows (no "restore from maximized"), `moveTop()` is a focus.
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub type Cb = Arc<dyn Fn(&Value) + Send + Sync>;

// ------------------------------------------------------------------ ids, modes, flags

static NEXT_ID: AtomicU64 = AtomicU64::new(1000);
/// Window ids of host-created windows (label `w<id>`): 1000 up, never colliding with the sidecar's 1, 2, ...
pub fn alloc_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::SeqCst)
}
/// No Tauri app: the headless harness, where the fake layer answers.
pub fn fake(ctx: &Ctx) -> bool {
    ctx.app.is_none()
}
/// Contract-test mode: headless harness with `PENNY_S10_TEST=1` (test channels, fake hooks).
pub fn test_mode(ctx: &Ctx) -> bool {
    ctx.app.is_none() && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1")
}

static ROOT: AtomicU64 = AtomicU64::new(0);
/// The main window (`root` / `win` of main.cjs).
pub fn root() -> Option<u64> {
    Some(ROOT.load(Ordering::SeqCst)).filter(|r| *r != 0)
}
pub fn set_root_id(id: u64) {
    ROOT.store(id, Ordering::SeqCst);
}
pub fn root_alive(ctx: &Ctx) -> bool {
    root().is_some_and(|r| alive(ctx, r))
}

static QUITTING: AtomicBool = AtomicBool::new(false);
/// `app.openalgoBackground?.quitting` (background owns it; it calls [`set_quitting`]).
/// `app.openalgoQuitting`: the host's quit flag (background.rs quit sequence) or the sidecar stand-in's `__win:flush`.
pub fn quitting() -> bool {
    QUITTING.load(Ordering::SeqCst) || crate::host::app_quitting()
}
pub fn set_quitting(v: bool) {
    QUITTING.store(v, Ordering::SeqCst);
}

// ------------------------------------------------------------------ small JS helpers

/// `JSON.stringify(v)`; `None` = `undefined` -> "undefined" (as it lands in generated code).
pub fn jstr(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(v) => super::ui_common::js_stringify(v),
    }
}
pub fn s(v: &str) -> String {
    super::ui_common::js_stringify(&Value::String(v.into()))
}
pub fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(|v| !super::ui_common::falsy(v))
}
pub fn l(key: &str) -> String {
    super::main_locale::l(key)
}
/// Field of a destructured argument object (`{a,b}=p`): undefined for non-objects.
pub fn field<'a>(p: &'a Value, k: &str) -> Option<&'a Value> {
    p.as_object().and_then(|o| o.get(k)).filter(|v| !crate::ipc::is_undef(v))
}
/// JS TypeError text of `const {k}=null` (destructuring a null / undefined argument).
pub fn destructure_err(k: &str, v: &Value) -> String {
    let what = if v.is_null() { "null" } else { "undefined" };
    format!("Cannot destructure property '{k}' of 'object {what}' as it is {what}.")
}
/// Argument `i` of a call with codec tags unwrapped; `None` = undefined.
pub fn arg(c: &crate::ipc::Call, i: usize) -> Option<Value> {
    c.args.get(i).filter(|v| !crate::ipc::is_undef(v)).cloned().map(crate::ipc::unwrap)
}
/// `{ok:true,data}` (data left out when undefined) / `{ok:false,error:{message}}`.
pub fn envelope(r: Result<Option<Value>, String>) -> Value {
    match r {
        Ok(Some(d)) => json!({"ok": true, "data": crate::ipc::wrap(d)}),
        Ok(None) => json!({"ok": true}),
        Err(m) => json!({"ok": false, "error": {"message": m}}),
    }
}
/// Object from pairs in order (JS object literal / spread order).
pub fn obj(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}
/// `{...a, ...b}`
pub fn spread(mut a: Map<String, Value>, b: &Value) -> Map<String, Value> {
    if let Some(o) = b.as_object() {
        for (k, v) in o {
            a.insert(k.clone(), v.clone());
        }
    }
    a
}
/// `crypto.randomUUID()`
pub fn uuid() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}
/// `new Date().toISOString()`
pub fn iso_now() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let ts = jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    format!("{}.{:03}Z", ts.strftime("%Y-%m-%dT%H:%M:%S"), ms.rem_euclid(1000))
}
fn num(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64())
}

// ------------------------------------------------------------------ per-window records (both modes)

#[derive(Default)]
struct Rec {
    listeners: Vec<(u64, String, Cb, bool)>,
    /// `getMinimumSize()` (Tauri has no getter)
    min: (f64, f64),
    /// creation `backgroundColor` (window-style's "dark" colour)
    bg: String,
    /// `win.__pennyBar` (frameless strip colour)
    bar: Option<String>,
    /// creation `titleBarOverlay` (None = the window has none: setTitleBarOverlay throws)
    overlay: Option<Value>,
    /// real mode: `wins::create` arguments until the first load
    pending: Option<Value>,
    loaded_once: bool,
    loading: bool,
}
fn recs() -> &'static Mutex<BTreeMap<u64, Rec>> {
    static R: OnceLock<Mutex<BTreeMap<u64, Rec>>> = OnceLock::new();
    R.get_or_init(Default::default)
}
static LISTENER_ID: AtomicU64 = AtomicU64::new(1);

fn add(win: u64, ev: &str, f: Cb, once: bool) -> u64 {
    let id = LISTENER_ID.fetch_add(1, Ordering::SeqCst);
    recs().lock().unwrap().entry(win).or_default().listeners.push((id, ev.to_string(), f, once));
    id
}
/// `win.on(ev, f)` / `webContents.on(ev, f)`; returns an id for [`off`].
pub fn on(win: u64, ev: &str, f: impl Fn(&Value) + Send + Sync + 'static) -> u64 {
    add(win, ev, Arc::new(f), false)
}
pub fn once(win: u64, ev: &str, f: impl Fn(&Value) + Send + Sync + 'static) -> u64 {
    add(win, ev, Arc::new(f), true)
}
pub fn off(win: u64, id: u64) {
    if let Some(r) = recs().lock().unwrap().get_mut(&win) {
        r.listeners.retain(|l| l.0 != id);
    }
}
/// Runs the listeners of one window event (outside the lock), in registration order.
pub fn dispatch(win: u64, ev: &str, data: &Value) {
    let fs: Vec<Cb> = {
        let mut g = recs().lock().unwrap();
        let Some(r) = g.get_mut(&win) else { return };
        match ev {
            "did-start-loading" => r.loading = true,
            "did-finish-load" => {
                r.loading = false;
                r.loaded_once = true;
            }
            _ => {}
        }
        let fs = r.listeners.iter().filter(|l| l.1 == ev).map(|l| l.2.clone()).collect();
        r.listeners.retain(|l| !(l.1 == ev && l.3));
        fs
    };
    for f in fs {
        f(data);
    }
    if ev == "closed" {
        recs().lock().unwrap().remove(&win);
    }
}
fn note_options(win: u64, o: &Value) {
    let mut g = recs().lock().unwrap();
    let r = g.entry(win).or_default();
    r.min = (num(o, "minWidth").unwrap_or(0.0), num(o, "minHeight").unwrap_or(0.0));
    r.bg = o.get("backgroundColor").and_then(|v| v.as_str()).unwrap_or("#FFFFFF").to_string();
    r.overlay = o.get("titleBarOverlay").filter(|v| v.is_object()).cloned();
}
pub fn set_bar(win: u64, color: &str) {
    recs().lock().unwrap().entry(win).or_default().bar = Some(color.into());
}
/// (dark background, dark strip, overlay of creation) for window-style.
pub fn style_info(win: u64) -> Option<(String, String, Option<Value>)> {
    let g = recs().lock().unwrap();
    let r = g.get(&win)?;
    Some((if r.bg.is_empty() { "#141414".into() } else { r.bg.clone() }, r.bar.clone().unwrap_or_else(|| "#181818".into()), r.overlay.clone()))
}
/// Windows this layer knows (host-created + the registered main window), in creation order.
pub fn known_windows() -> Vec<u64> {
    recs().lock().unwrap().keys().copied().collect()
}
/// The sidecar's main window, registered by window-manager's stand-in: its creation options are main.cjs's.
pub fn adopt(win: u64, options: &Value) {
    note_options(win, options);
}

// ------------------------------------------------------------------ fake layer (headless harness)

#[derive(Clone)]
struct FWin {
    bounds: [f64; 4],
    visible: bool,
    minimized: bool,
    maximized: bool,
    fullscreen: bool,
    destroyed: bool,
}
struct Fake {
    wins: BTreeMap<u64, FWin>,
    log: Vec<Value>,
    script: Vec<(String, Value)>,
    fail: HashMap<String, u32>,
    displays: Vec<Value>,
    dialog_response: u64,
    gpu_active: bool,
}
fn default_displays() -> Vec<Value> {
    vec![json!({"id": 1, "bounds": {"x": 0, "y": 0, "width": 1920, "height": 1080}, "workArea": {"x": 0, "y": 0, "width": 1920, "height": 1040}})]
}
fn fk() -> &'static Mutex<Fake> {
    static F: OnceLock<Mutex<Fake>> = OnceLock::new();
    F.get_or_init(|| {
        Mutex::new(Fake {
            wins: BTreeMap::new(),
            log: Vec::new(),
            script: Vec::new(),
            fail: HashMap::new(),
            displays: default_displays(),
            dialog_response: 1,
            gpu_active: false,
        })
    })
}
/// Writes one entry to the fake log (headless only).
pub fn flog(v: Value) {
    fk().lock().unwrap().log.push(v);
}
fn fwin(id: u64) -> Option<FWin> {
    fk().lock().unwrap().wins.get(&id).cloned().filter(|w| !w.destroyed)
}
fn fset(id: u64, f: impl FnOnce(&mut FWin)) {
    if let Some(w) = fk().lock().unwrap().wins.get_mut(&id) {
        f(w);
    }
}
const DESTROYED: &str = "Object has been destroyed";
/// Fake mode: gpu-safe `active.value` of this run.
pub fn fake_gpu_active() -> bool {
    fk().lock().unwrap().gpu_active
}
fn fake_new(id: u64, o: &Value) {
    let wa = primary_fake()["workArea"].clone();
    let (w, h) = (num(o, "width").unwrap_or(800.0), num(o, "height").unwrap_or(600.0));
    let x = num(o, "x").unwrap_or_else(|| (num(&wa, "x").unwrap_or(0.0) + (num(&wa, "width").unwrap_or(1920.0) - w) / 2.0).round());
    let y = num(o, "y").unwrap_or_else(|| (num(&wa, "y").unwrap_or(0.0) + (num(&wa, "height").unwrap_or(1040.0) - h) / 2.0).round());
    let fw = FWin { bounds: [x, y, w, h], visible: o.get("show") != Some(&Value::Bool(false)), minimized: false, maximized: false, fullscreen: false, destroyed: false };
    fk().lock().unwrap().wins.insert(id, fw);
}
fn primary_fake() -> Value {
    fk().lock().unwrap().displays.first().cloned().unwrap_or_else(|| default_displays()[0].clone())
}

// ------------------------------------------------------------------ host access (real mode)

fn host(ctx: &Ctx) -> Option<Arc<crate::host::Host>> {
    crate::host::host(ctx.app.as_ref()?)
}
fn window(ctx: &Ctx, id: u64) -> Option<tauri::WebviewWindow> {
    use tauri::Manager as _;
    ctx.app.as_ref()?.get_webview_window(&crate::wins::label(id))
}
fn pending(id: u64) -> bool {
    recs().lock().unwrap().get(&id).is_some_and(|r| r.pending.is_some())
}

/// Installs the `wins` listener once (real mode): every window event of every window reaches [`dispatch`].
fn install_real() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::wins::add_listener(Arc::new(|id, ev, data| dispatch(id, ev, data)));
}

// ------------------------------------------------------------------ window operations

/// `new BrowserWindow(options)`. `options` as the JS gives them (paths relative to the app root: `icon`, and
/// `webPreferences.preload`); `extra` goes to `wins::create` (`popups`, `guard`). The real window appears at the first
/// [`load`] (Tauri creates a window together with its page).
pub fn create(ctx: &Ctx, id: u64, options: &Value, extra: Value) {
    note_options(id, options);
    let preload = options.pointer("/webPreferences/preload").and_then(|v| v.as_str()).map(String::from);
    if fake(ctx) {
        fake_new(id, options);
        flog(json!({"op": "create", "win": id, "options": options, "preload": preload}));
        super::window_style::paint_new(ctx, id);
        return;
    }
    install_real();
    let mut o = options.clone();
    if let Some(m) = o.as_object_mut() {
        m.shift_remove("webPreferences");
    }
    let mut a = json!({"win": id, "preload": preload, "options": o, "owner": "host"});
    if let (Some(m), Some(e)) = (a.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            m.insert(k.clone(), v.clone());
        }
    }
    recs().lock().unwrap().entry(id).or_default().pending = Some(a);
    super::window_style::paint_new(ctx, id);
}

/// `win.loadFile(file, {query})`: resolves after did-finish-load; Err = the load failed.
pub async fn load(ctx: &Ctx, id: u64, file: &str, query: &[(&str, String)]) -> Result<(), String> {
    if fake(ctx) {
        if fwin(id).is_none() {
            return Err(DESTROYED.into());
        }
        let mut e = json!({"op": "load", "win": id, "file": file});
        if !query.is_empty() {
            e["query"] = Value::Object(query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect());
        }
        flog(e);
        let fail = {
            let mut g = fk().lock().unwrap();
            match g.fail.get_mut(file) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    true
                }
                _ => false,
            }
        };
        if fail {
            return Err("ERR_FAILED (-2) loading '".to_string() + file + "'");
        }
        let first = {
            let mut g = recs().lock().unwrap();
            let r = g.entry(id).or_default();
            let f = !r.loaded_once;
            r.loaded_once = true;
            f
        };
        dispatch(id, "dom-ready", &Value::Null);
        dispatch(id, "did-finish-load", &Value::Null);
        if first {
            dispatch(id, "ready-to-show", &Value::Null);
        }
        return Ok(());
    }
    let h = host(ctx).ok_or("no host")?;
    let mut spec = file.to_string();
    if !query.is_empty() {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in query {
            q.append_pair(k, v);
        }
        spec = format!("{spec}?{}", q.finish());
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let tx = Mutex::new(Some(tx));
    let lid = once(id, "did-finish-load", move |_| {
        if let Some(t) = tx.lock().unwrap().take() {
            let _ = t.send(());
        }
    });
    let args = recs().lock().unwrap().get_mut(&id).and_then(|r| r.pending.take());
    let started = match args {
        Some(mut a) => {
            a["file"] = json!(spec);
            crate::wins::create(&h, a).await.map(|_| ())
        }
        None => match window(ctx, id) {
            Some(w) => {
                let u = url::Url::parse(crate::wins::APP_BASE).unwrap().join(spec.trim_start_matches("renderer/")).map_err(|e| crate::wins::err(e.to_string()));
                u.and_then(|u| w.navigate(u).map_err(|e| crate::wins::err(e.to_string())))
            }
            None => Err(crate::wins::err(DESTROYED)),
        },
    };
    if let Err(e) = started {
        off(id, lid);
        return Err(e.get("message").and_then(|m| m.as_str()).unwrap_or("load failed").to_string());
    }
    match tokio::time::timeout(Duration::from_secs(30), rx).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(DESTROYED.into()),
        Err(_) => {
            off(id, lid);
            Err("ERR_TIMED_OUT (-7) loading '".to_string() + file + "'")
        }
    }
}

/// `webContents.executeJavaScript(code)`: the page value (codec tags unwrapped); Err = the page threw / window gone.
pub async fn eval(ctx: &Ctx, id: u64, code: &str) -> Result<Value, String> {
    if fake(ctx) {
        if fwin(id).is_none() {
            return Err(DESTROYED.into());
        }
        flog(json!({"op": "eval", "win": id, "code": code}));
        let ans = fk().lock().unwrap().script.iter().find(|(k, _)| code.contains(k.as_str())).map(|(_, v)| v.clone());
        return match ans {
            Some(v) => match v.get("$throw") {
                Some(m) => Err(crate::jsutil::js_string(m)),
                None => Ok(v),
            },
            None => Ok(Value::Null),
        };
    }
    if pending(id) || window(ctx, id).is_none() {
        return Err(DESTROYED.into());
    }
    super::agents2_common::execute_js(ctx, id, code).await
}
/// `void webContents.executeJavaScript(code).catch(()=>{})`
pub fn eval_detached(ctx: &Arc<Ctx>, id: u64, code: &str) {
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "eval", "win": id, "code": code}));
        }
        return;
    }
    let (ctx, code) = (ctx.clone(), code.to_string());
    tauri::async_runtime::spawn(async move {
        let _ = eval(&ctx, id, &code).await;
    });
}
/// `webContents.insertCSS(css)` (the fake electron's `<style>` insertion in the real app)
pub fn insert_css(ctx: &Arc<Ctx>, id: u64, css: &str) {
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "insertCSS", "win": id, "css": css}));
        }
        return;
    }
    let js = format!("(()=>{{const s=document.createElement(\"style\");s.textContent={};(document.head||document.documentElement).appendChild(s);return true;}})()", s(css));
    eval_detached(ctx, id, &js);
}
/// `webContents.send(ch, ...args)`
pub fn send(ctx: &Ctx, id: u64, ch: &str, args: Vec<Value>) {
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "send", "win": id, "ch": ch, "args": args}));
        }
        return;
    }
    ctx.emit(id, ch, args.into_iter().map(crate::ipc::wrap).collect());
}

/// `!win.isDestroyed()` (a created window not yet loaded counts as alive)
pub fn alive(ctx: &Ctx, id: u64) -> bool {
    if fake(ctx) {
        return fwin(id).is_some();
    }
    pending(id) || window(ctx, id).is_some()
}
fn op(ctx: &Ctx, id: u64, name: &str, f: impl FnOnce(&tauri::WebviewWindow), fstate: impl FnOnce(&mut FWin)) {
    if fake(ctx) {
        if fwin(id).is_some() {
            fset(id, fstate);
            flog(json!({"op": name, "win": id}));
        }
        return;
    }
    if let Some(w) = window(ctx, id) {
        f(&w);
        if matches!(name, "show" | "hide" | "restore") {
            super::background::window_event(id);
        }
    }
}
pub fn show(ctx: &Ctx, id: u64) {
    op(ctx, id, "show", |w| {
        let _ = w.show();
    }, |w| w.visible = true);
}
pub fn hide(ctx: &Ctx, id: u64) {
    op(ctx, id, "hide", |w| {
        let _ = w.hide();
    }, |w| w.visible = false);
}
pub fn focus(ctx: &Ctx, id: u64) {
    op(ctx, id, "focus", |w| {
        let _ = w.set_focus();
    }, |_| {});
}
pub fn move_top(ctx: &Ctx, id: u64) {
    op(ctx, id, "moveTop", |w| {
        let _ = w.set_focus();
    }, |_| {});
}
pub fn restore(ctx: &Ctx, id: u64) {
    op(ctx, id, "restore", |w| {
        if w.is_minimized().unwrap_or(false) {
            let _ = w.unminimize();
        }
        let _ = w.show();
    }, |w| {
        w.minimized = false;
        w.visible = true;
    });
}
/// `win.destroy()`: 'closed' without 'close'.
pub fn destroy(ctx: &Ctx, id: u64) {
    if fake(ctx) {
        if fwin(id).is_some() {
            fset(id, |w| w.destroyed = true);
            flog(json!({"op": "destroy", "win": id}));
            dispatch(id, "closed", &Value::Null);
        }
        return;
    }
    if recs().lock().unwrap().get_mut(&id).and_then(|r| r.pending.take()).is_some() {
        dispatch(id, "closed", &Value::Null);
        return;
    }
    if let Some(w) = window(ctx, id) {
        let _ = w.destroy();
    }
}
/// `win.close()`: 'close', then 'closed'.
pub fn close(ctx: &Ctx, id: u64) {
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "close", "win": id}));
            fake_close(id);
        }
        return;
    }
    if pending(id) {
        dispatch(id, "close", &Value::Null);
        destroy(ctx, id);
        return;
    }
    if let Some(h) = host(ctx) {
        crate::wins::request_close(&h, id);
    }
}
fn fake_close(id: u64) {
    dispatch(id, "close", &Value::Null);
    fset(id, |w| w.destroyed = true);
    dispatch(id, "closed", &Value::Null);
}
pub fn set_title(ctx: &Ctx, id: u64, title: &str) {
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "setTitle", "win": id, "title": title}));
        }
        return;
    }
    if let Some(w) = window(ctx, id) {
        let _ = w.set_title(title);
    }
}
pub fn is_minimized(ctx: &Ctx, id: u64) -> bool {
    if fake(ctx) {
        return fwin(id).is_some_and(|w| w.minimized);
    }
    window(ctx, id).is_some_and(|w| w.is_minimized().unwrap_or(false))
}
pub fn is_maximized(ctx: &Ctx, id: u64) -> bool {
    if fake(ctx) {
        return fwin(id).is_some_and(|w| w.maximized);
    }
    window(ctx, id).is_some_and(|w| w.is_maximized().unwrap_or(false))
}
pub fn is_fullscreen(ctx: &Ctx, id: u64) -> bool {
    if fake(ctx) {
        return fwin(id).is_some_and(|w| w.fullscreen);
    }
    window(ctx, id).is_some_and(|w| w.is_fullscreen().unwrap_or(false))
}
/// `webContents.isLoadingMainFrame()`
pub fn is_loading(ctx: &Ctx, id: u64) -> bool {
    if fake(ctx) {
        return false;
    }
    recs().lock().unwrap().get(&id).is_some_and(|r| r.pending.is_some() || r.loading || !r.loaded_once)
}
/// `win.getBounds()` -> {x,y,width,height}
pub fn bounds(ctx: &Ctx, id: u64) -> Value {
    if fake(ctx) {
        let b = fk().lock().unwrap().wins.get(&id).map(|w| w.bounds).unwrap_or([0.0; 4]);
        return json!({"x": b[0], "y": b[1], "width": b[2], "height": b[3]});
    }
    if let Some(a) = recs().lock().unwrap().get(&id).and_then(|r| r.pending.clone()) {
        let o = &a["options"];
        let wa = primary(ctx)["workArea"].clone();
        let (w, h) = (num(o, "width").unwrap_or(800.0), num(o, "height").unwrap_or(600.0));
        let x = ((num(&wa, "width").unwrap_or(1920.0) - w) / 2.0 + num(&wa, "x").unwrap_or(0.0)).round();
        let y = ((num(&wa, "height").unwrap_or(1040.0) - h) / 2.0 + num(&wa, "y").unwrap_or(0.0)).round();
        return json!({"x": x, "y": y, "width": w, "height": h});
    }
    window(ctx, id).map(|w| crate::wins::bounds_of(&w)).unwrap_or_else(|| json!({"x": 0, "y": 0, "width": 0, "height": 0}))
}
pub fn set_bounds(ctx: &Ctx, id: u64, b: &Value) {
    if fake(ctx) {
        if fwin(id).is_some() {
            fset(id, |w| {
                w.bounds = [num(b, "x").unwrap_or(w.bounds[0]), num(b, "y").unwrap_or(w.bounds[1]), num(b, "width").unwrap_or(w.bounds[2]), num(b, "height").unwrap_or(w.bounds[3])]
            });
            flog(json!({"op": "setBounds", "win": id, "bounds": b}));
        }
        return;
    }
    if let Some(w) = window(ctx, id) {
        let _ = crate::wins::set_bounds(&w, num(b, "x"), num(b, "y"), num(b, "width"), num(b, "height"));
    }
}
/// `w.setBounds(screen.getAllDisplays()[i].workArea)`. In physical pixels: with monitors of different scale the logical
/// rectangle of another monitor, put through the scale of the one the window is on, lands in the wrong place.
pub fn fill_display(ctx: &Ctx, id: u64, i: usize) {
    if fake(ctx) {
        if let Some(d) = displays(ctx).get(i) {
            set_bounds(ctx, id, &d["workArea"]);
        }
        return;
    }
    let (Some(w), Some(m)) = (window(ctx, id), monitors(ctx).into_iter().nth(i)) else { return };
    let wa = m.work_area();
    let _ = w.set_position(wa.position);
    // after the move: the frame in the pixels of the new monitor
    if let (Ok(o), Ok(n)) = (w.outer_size(), w.inner_size()) {
        let _ = w.set_size(inner_for((wa.size.width, wa.size.height), (o.width, o.height), (n.width, n.height)));
    }
}
/// Inner size that makes the outer size `want`, from the window's present outer and inner size.
fn inner_for(want: (u32, u32), outer: (u32, u32), inner: (u32, u32)) -> tauri::PhysicalSize<u32> {
    let f = |w: u32, o: u32, n: u32| w.saturating_sub(o.saturating_sub(n)).max(1);
    tauri::PhysicalSize::new(f(want.0, outer.0, inner.0), f(want.1, outer.1, inner.1))
}
#[cfg(test)]
mod tests {
    #[test]
    fn inner_for_frame() {
        let t = |a, b, c| { let s = super::inner_for(a, b, c); (s.width, s.height) };
        assert_eq!(t((2880, 1560), (1216, 839), (1200, 800)), (2864, 1521)); // 150% monitor, framed window
        assert_eq!(t((1920, 1040), (800, 600), (800, 600)), (1920, 1040)); // frameless
        assert_eq!(t((10, 10), (40, 40), (1, 1)), (1, 1));
    }
}
pub fn min_size(id: u64) -> (f64, f64) {
    recs().lock().unwrap().get(&id).map(|r| r.min).unwrap_or((0.0, 0.0))
}
pub fn set_min_size(ctx: &Ctx, id: u64, w: f64, h: f64) {
    recs().lock().unwrap().entry(id).or_default().min = (w, h);
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "setMinimumSize", "win": id, "size": [w, h]}));
        }
        return;
    }
    if let Some(win) = window(ctx, id) {
        let v = if w <= 0.0 && h <= 0.0 { None } else { Some(tauri::LogicalSize::new(w, h)) };
        let _ = win.set_min_size(v);
    }
}
pub fn set_background_color(ctx: &Ctx, id: u64, color: &str) {
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "setBackgroundColor", "win": id, "color": color}));
        }
        return;
    }
    if let Some(w) = window(ctx, id) {
        let _ = w.set_background_color(crate::wins::parse_color(color));
    }
}
/// `win.setTitleBarOverlay({color, symbolColor})`: false when the window has no overlay (Electron throws).
pub fn set_overlay(ctx: &Ctx, id: u64, color: &str, symbol: &str) -> bool {
    let Some(ov) = recs().lock().unwrap().get(&id).and_then(|r| r.overlay.clone()) else { return false };
    if fake(ctx) {
        if fwin(id).is_some() {
            flog(json!({"op": "setTitleBarOverlay", "win": id, "overlay": {"color": color, "symbolColor": symbol}}));
        }
        return true;
    }
    let mut o = ov;
    o["color"] = json!(color);
    o["symbolColor"] = json!(symbol);
    if let Some(w) = window(ctx, id) {
        let _ = w.eval(format!("window.__pennySetOverlay&&window.__pennySetOverlay({o})"));
    }
    true
}

// ------------------------------------------------------------------ screen

/// The monitors, primary first (the order of [`displays`]).
fn monitors(ctx: &Ctx) -> Vec<tauri::Monitor> {
    let Some(app) = ctx.app.as_ref() else { return Vec::new() };
    let primary = app.primary_monitor().ok().flatten().map(|m| *m.position());
    let mut v = app.available_monitors().unwrap_or_default();
    v.sort_by_key(|m| primary != Some(*m.position()));
    v
}
/// `screen.getAllDisplays()`: [{id, bounds, workArea}] in logical px, primary first.
pub fn displays(ctx: &Ctx) -> Vec<Value> {
    if fake(ctx) {
        return fk().lock().unwrap().displays.clone();
    }
    let out: Vec<Value> = monitors(ctx)
        .iter()
        .map(|m| {
            let sf = m.scale_factor();
            let (p, sz, wa) = (m.position(), m.size(), m.work_area());
            let lg = |x: f64| (x / sf).round();
            let name = m.name().cloned().unwrap_or_default();
            let id = name.bytes().fold(0x811c9dc5u32, |acc, b| (acc ^ b as u32).wrapping_mul(0x01000193));
            json!({"id": id,
                "bounds": {"x": lg(p.x as f64), "y": lg(p.y as f64), "width": lg(sz.width as f64), "height": lg(sz.height as f64)},
                "workArea": {"x": lg(wa.position.x as f64), "y": lg(wa.position.y as f64), "width": lg(wa.size.width as f64), "height": lg(wa.size.height as f64)}})
        })
        .collect();
    if out.is_empty() {
        default_displays()
    } else {
        out
    }
}
pub fn primary(ctx: &Ctx) -> Value {
    displays(ctx).into_iter().next().unwrap_or_else(|| default_displays()[0].clone())
}
/// `screen.getPrimaryDisplay().workAreaSize` -> (width, height)
pub fn work_area_size(ctx: &Ctx) -> (f64, f64) {
    let wa = primary(ctx)["workArea"].clone();
    (num(&wa, "width").unwrap_or(1920.0), num(&wa, "height").unwrap_or(1040.0))
}
/// `screen.getDisplayMatching(rect)`: the display with the largest overlap (first on ties); none overlaps -> primary.
pub fn display_matching(ctx: &Ctx, b: &Value) -> Value {
    let ds = displays(ctx);
    let (x, y, w, h) = (num(b, "x").unwrap_or(0.0), num(b, "y").unwrap_or(0.0), num(b, "width").unwrap_or(0.0), num(b, "height").unwrap_or(0.0));
    let mut best: Option<(f64, &Value)> = None;
    for d in &ds {
        let db = &d["bounds"];
        let (dx, dy, dw, dh) = (num(db, "x").unwrap_or(0.0), num(db, "y").unwrap_or(0.0), num(db, "width").unwrap_or(0.0), num(db, "height").unwrap_or(0.0));
        let ix = ((x + w).min(dx + dw) - x.max(dx)).max(0.0);
        let iy = ((y + h).min(dy + dh) - y.max(dy)).max(0.0);
        let a = ix * iy;
        if a > 0.0 && best.is_none_or(|(ba, _)| a > ba) {
            best = Some((a, d));
        }
    }
    best.map(|(_, d)| d.clone()).unwrap_or_else(|| ds.first().cloned().unwrap_or_else(|| default_displays()[0].clone()))
}

// ------------------------------------------------------------------ dialog, gpu, error log (fake hooks in tests)

/// `dialog.showMessageBox(options)` -> response index.
pub async fn message_box(ctx: &Ctx, options: Value) -> usize {
    if fake(ctx) {
        let r = {
            let mut g = fk().lock().unwrap();
            g.log.push(json!({"op": "dialog", "options": options}));
            g.dialog_response as usize
        };
        return r;
    }
    let strs = |k: &str| options.get(k).and_then(|v| v.as_str()).map(String::from);
    let buttons: Vec<String> = options.get("buttons").and_then(|v| v.as_array()).map(|a| a.iter().map(crate::jsutil::js_string).collect()).unwrap_or_default();
    let cancel = options.get("cancelId").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    super::toss_backend::show_message_box(
        ctx,
        root(),
        &strs("type").unwrap_or_default(),
        buttons,
        cancel,
        strs("title"),
        strs("message").unwrap_or_default(),
        strs("detail"),
    )
    .await
    .unwrap_or(cancel)
}

// ------------------------------------------------------------------ test channels

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() {
        install_real();
    }
    if !test_mode(ctx) {
        return;
    }
    r.handle("__test:win:log", |_c| async move { Ok(crate::ipc::wrap(Value::Array(std::mem::take(&mut fk().lock().unwrap().log)))) });
    r.handle("__test:win:script", |c| async move {
        let list = arg(&c, 0).and_then(|v| v.as_array().cloned()).unwrap_or_default();
        fk().lock().unwrap().script = list.iter().filter_map(|p| Some((p.get(0)?.as_str()?.to_string(), p.get(1).cloned().unwrap_or(Value::Null)))).collect();
        Ok(Value::Null)
    });
    r.handle("__test:win:fail", |c| async move {
        let f = arg(&c, 0).map(|v| crate::jsutil::js_string(&v)).unwrap_or_default();
        let n = arg(&c, 1).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        fk().lock().unwrap().fail.insert(f, n);
        Ok(Value::Null)
    });
    r.handle("__test:win:displays", |c| async move {
        fk().lock().unwrap().displays = arg(&c, 0).and_then(|v| v.as_array().cloned()).unwrap_or_else(default_displays);
        Ok(Value::Null)
    });
    r.handle("__test:win:dialog", |c| async move {
        fk().lock().unwrap().dialog_response = arg(&c, 0).and_then(|v| v.as_u64()).unwrap_or(1);
        Ok(Value::Null)
    });
    // a plain window made by the test (the main window of main.cjs): no log entry
    r.handle("__test:win:new", |c| async move {
        let o = arg(&c, 0).unwrap_or_else(|| json!({}));
        let id = alloc_id();
        note_options(id, &o);
        fake_new(id, &o);
        super::window_style::paint_new(&c.ctx, id);
        Ok(json!(id))
    });
    // the user's X: 'close' then 'closed'
    r.handle("__test:win:user-close", |c| async move {
        let id = arg(&c, 0).and_then(|v| v.as_u64()).unwrap_or(0);
        if fwin(id).is_some() {
            fake_close(id);
        }
        Ok(Value::Null)
    });
    r.handle("__test:win:state", |c| async move {
        let id = arg(&c, 0).and_then(|v| v.as_u64()).unwrap_or(0);
        let p = arg(&c, 1).unwrap_or(Value::Null);
        fset(id, |w| {
            if let Some(b) = p.get("minimized").and_then(|v| v.as_bool()) {
                w.minimized = b;
            }
            if let Some(b) = p.get("maximized").and_then(|v| v.as_bool()) {
                w.maximized = b;
            }
            if let Some(b) = p.get("bounds") {
                w.bounds = [num(b, "x").unwrap_or(0.0), num(b, "y").unwrap_or(0.0), num(b, "width").unwrap_or(0.0), num(b, "height").unwrap_or(0.0)];
            }
        });
        if let Some(m) = p.get("min").and_then(|v| v.as_array()) {
            let g = |i: usize| m.get(i).and_then(|v| v.as_f64()).unwrap_or(0.0);
            recs().lock().unwrap().entry(id).or_default().min = (g(0), g(1));
        }
        Ok(Value::Null)
    });
    r.handle("__test:win:quitting", |c| async move {
        set_quitting(truthy(arg(&c, 0).as_ref()));
        Ok(Value::Null)
    });
}

// ------------------------------------------------------------------ data hub windows

/// `require('./toss-backend.cjs').attachTossWindow(w)`: toss_stream gets the window and its 'closed'.
pub fn attach_toss(ctx: &Ctx, id: u64) {
    if fake(ctx) {
        flog(json!({"op": "attachToss", "win": id}));
        return;
    }
    super::toss_stream::attach_window(id);
    once(id, "closed", move |_| super::toss_stream::window_closed(id));
}
/// `require('./broker-backend.cjs').attachBrokerWindow(w)`
pub fn attach_broker(ctx: &Ctx, id: u64) {
    if fake(ctx) {
        flog(json!({"op": "attachBroker", "win": id}));
        return;
    }
    super::broker_backend::attach_window(id);
    once(id, "closed", move |_| super::broker_backend::window_closed(id));
}
