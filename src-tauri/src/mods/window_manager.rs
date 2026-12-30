//! Port of `window-manager.cjs` (`registerWindows(root)`): detached chart windows, monitor windows, panel windows, the
//! Market Compass window and their 20 channels: `window:edit-tools|save-state|context|monitor|detach|reattach-all|reattach`,
//! `compass:history|history-batch|send-ai|context|open-options|open`, `market:sentiment`, `panel:detach|attach|conversation|snapshot|
//! action|open-symbol`. Every channel answers `{ok,data}` / `{ok:false,error:{message}}` and only for windows it knows
//! (the main window and the ones it opened). Recovery file `<userData>/detached-workspaces.json` (same bytes, .tmp + rename),
//! [`flush`] (background's quit) and [`restore`] (after the main window is ready) as `app.openalgoWindowState` /
//! the returned object of the JS.
//! Host entry points: [`set_root`] (main window known: the sidecar stand-in sends `__win:root`, or [`create_main_window`]
//! from main.rs), [`flush`], [`restore`], [`agent_target`] (agent-bridge's target window rule), [`is_auxiliary`] /
//! [`panel_tab`] (background's `isMain`), win_common::set_quitting (background's quitting flag).
//! Contract mode: `compass:history` / `market:sentiment` answer a fixed stub (`{stub, req}`) like the JS test's stubs (a batch
//! item: the single answer for that request); the
//! real readers are compass_history / rust-core sentiment. Differences: ids are host window ids (1000 up).
use super::win_common as wc;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// Same list as window-manager.cjs / layout-store.cjs (every mode the #mode picker offers).
const MODES: [&str; 12] = ["sample", "free", "toss", "kis", "kiwoom", "ls", "meritz", "daishin", "kb", "btc", "crypto_upbit", "crypto_binance"];
const PANELS: [&str; 13] = ["backtest", "script", "watch", "order", "macro", "ai", "news", "account", "flow", "data", "objects", "alerts", "layers"];

struct Wm {
    file: PathBuf,
    main: Option<u64>,
    windows: Vec<(u64, Map<String, Value>)>,
    screen: Value,
    frozen: bool,
    recovered: Vec<Value>,
    restore_started: bool,
    compass: Option<u64>,
    subpanels: Vec<(String, u64)>,
    owners: HashMap<u64, u64>,
    panel: HashMap<u64, String>,
    attached: HashSet<u64>,
    aux: HashSet<u64>,
}
static WM: Mutex<Option<Wm>> = Mutex::new(None);
fn with<T>(f: impl FnOnce(&mut Wm) -> T) -> Option<T> {
    WM.lock().unwrap().as_mut().map(f)
}

fn l(k: &str) -> String {
    wc::l(k)
}
fn js(v: &Value) -> String {
    crate::jsutil::js_string(v)
}

// ------------------------------------------------------------------ recovery file

fn save_recovery(w: &Wm) {
    let text = super::ui_common::js_stringify(&Value::Array(w.recovered.clone()));
    let mut tmp = w.file.as_os_str().to_os_string();
    tmp.push(".tmp");
    if penny_core::user_json::before_replace(&w.file).is_ok() && std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &w.file);
    }
}
fn remember(id: &str, tabs: Vec<Value>) {
    with(|w| {
        w.recovered.retain(|x| x.get("id").and_then(|v| v.as_str()) != Some(id));
        w.recovered.push(json!({"id": id, "tabs": tabs}));
        save_recovery(w);
    });
}
fn forget(id: &str) {
    with(|w| {
        w.recovered.retain(|x| x.get("id").and_then(|v| v.as_str()) != Some(id));
        save_recovery(w);
    });
}

/// `validate(t)`: a tab of a detached window.
pub fn validate(t: Option<&Value>) -> Result<Value, String> {
    let bad = || l("ui.50352dd33371");
    let t = t.filter(|t| !super::ui_common::falsy(t)).ok_or_else(bad)?;
    let mode_ok = wc::field(t, "mode").and_then(|m| m.as_str()).is_some_and(|m| MODES.contains(&m));
    let ws = wc::field(t, "workspace").filter(|w| !super::ui_common::falsy(w));
    let panes_ok = ws.and_then(|w| wc::field(w, "panes")).and_then(|p| p.as_array()).is_some_and(|p| p.len() <= 16);
    if !mode_ok || ws.is_none() || !panes_ok {
        return Err(bad());
    }
    let mut o = t.as_object().cloned().unwrap_or_default();
    let idv = o.get("id").cloned();
    let id_s = idv.as_ref().map(js).unwrap_or_else(|| "undefined".into());
    let id_ok = (1..=80).contains(&id_s.chars().count()) && id_s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if id_ok {
        if let Some(v) = idv {
            o.insert("id".into(), v);
        }
    } else {
        o.insert("id".into(), json!(wc::uuid()));
    }
    let title = o.get("title").filter(|v| !super::ui_common::falsy(v)).map(js).unwrap_or_default();
    o.insert("title".into(), json!(crate::jsutil::slice16(&title, 60)));
    Ok(Value::Object(o))
}
fn validate_all(a: &[Value]) -> Result<Vec<Value>, String> {
    a.iter().map(|t| validate(Some(t))).collect()
}

// ------------------------------------------------------------------ window registry

fn context(win: u64) -> Option<Map<String, Value>> {
    with(|w| w.windows.iter().find(|(id, _)| *id == win).map(|(_, c)| c.clone())).flatten()
}
fn set_ctx(win: u64, k: &str, v: Value) {
    with(|w| {
        if let Some((_, c)) = w.windows.iter_mut().find(|(id, _)| *id == win) {
            c.insert(k.into(), v);
        }
    });
}
fn main_win() -> Option<u64> {
    with(|w| w.main).flatten()
}
fn root_win() -> u64 {
    wc::root().unwrap_or(0)
}
fn drop_window(win: u64) {
    with(|w| {
        w.windows.retain(|(id, _)| *id != win);
        if w.main == Some(win) {
            w.main = w.windows.first().map(|(id, _)| *id);
        }
    });
}
/// `register(w, context)`
fn register_window(win: u64, ctx_obj: Map<String, Value>) {
    let detached = wc::truthy(ctx_obj.get("detached"));
    with(|w| {
        if detached {
            w.aux.insert(win);
        }
        w.windows.retain(|(id, _)| *id != win);
        w.windows.push((win, ctx_obj));
    });
    wc::on(win, "closed", move |_| drop_window(win));
}
/// `w.openalgoAuxiliary` (background.cjs `isMain`)
pub fn is_auxiliary(win: u64) -> bool {
    with(|w| w.aux.contains(&win)).unwrap_or(false)
}
/// `w.openalgoPanel`
pub fn panel_tab(win: u64) -> Option<String> {
    with(|w| w.panel.get(&win).cloned()).flatten()
}

/// `registerWindows(root)`: the main window is `root`. Reads the recovery file.
pub fn set_root(ctx: &Arc<Ctx>, root: u64) {
    let file = ctx.user_data.join("detached-workspaces.json");
    let recovered = penny_core::user_json::read(&file).and_then(|v| v.as_array().cloned()).unwrap_or_default();
    wc::set_root_id(root);
    *WM.lock().unwrap() = Some(Wm {
        file,
        main: Some(root),
        windows: vec![(root, wc::obj(vec![("id", json!("main")), ("detached", json!(false))]))],
        screen: Value::Null,
        frozen: false,
        recovered,
        restore_started: false,
        compass: None,
        subpanels: Vec::new(),
        owners: HashMap::new(),
        panel: HashMap::new(),
        attached: HashSet::new(),
        aux: HashSet::new(),
    });
    wc::on(root, "closed", move |_| drop_window(root));
    super::backtest_lab_window::dev_switch(ctx);
}

/// main.rs (Node-free boot): creates the main window as main.cjs did (hidden while the splash shows), registers it as
/// root, fits it and attaches it to the toss stream. The page is loaded with [`load_main`] (after the security boot).
pub fn create_main_window(ctx: &Arc<Ctx>, show: bool) -> u64 {
    let (ww, wh) = wc::work_area_size(ctx);
    let id = wc::alloc_id();
    let mut o = wc::obj(vec![
        ("width", json!(1440f64.min(ww))),
        ("height", json!(960f64.min(wh))),
        ("minWidth", json!(800f64.min(ww))),
        ("minHeight", json!(600f64.min(wh))),
        ("icon", json!(super::app_icon::option(ctx))),
        ("title", json!(format!("Penny Chart {}", ctx.version))),
        ("titleBarStyle", json!("hidden")),
        ("titleBarOverlay", json!({"color": "#181818", "symbolColor": "#c1c1c1", "height": 38})),
        ("backgroundColor", json!("#141414")),
    ]);
    if !show {
        o.insert("show".into(), json!(false));
    }
    o.insert("webPreferences".into(), json!({"preload": "preload.cjs", "nodeIntegration": false, "contextIsolation": true, "sandbox": true, "backgroundThrottling": false}));
    wc::create(ctx, id, &Value::Object(o), json!({"popups": true}));
    set_root(ctx, id);
    super::fit_window::attach(ctx, id);
    wc::attach_toss(ctx, id);
    id
}
/// `win.loadFile('renderer/index.html')` of the main window.
pub async fn load_main(ctx: &Arc<Ctx>, id: u64) -> Result<(), String> {
    wc::load(ctx, id, "renderer/index.html", &[]).await
}

// ------------------------------------------------------------------ shared steps

async fn return_tabs(ctx: &Arc<Ctx>, from: u64, tabs: &[Value]) -> Result<(), String> {
    let target = main_win().filter(|m| *m != from && wc::alive(ctx, *m)).ok_or_else(|| l("ui.7083e887c424"))?;
    let state = wc::eval(ctx, target, "window.desktopUI?.getState()").await?;
    if super::ui_common::falsy(&state) {
        return Err(l("ui.2eeff2794513"));
    }
    let have: Vec<Value> = state.get("tabs").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let extra = tabs.iter().filter(|t| !have.iter().any(|s| s.get("id").is_some() && s.get("id") == t.get("id"))).count();
    if have.len() + extra > 12 {
        return Err(l("ui.ee706e02f5f9"));
    }
    wc::eval(ctx, target, &format!("window.desktopUI.receive({})", wc::jstr(Some(&Value::Array(tabs.to_vec()))))).await?;
    wc::restore(ctx, target);
    wc::show(ctx, target);
    wc::focus(ctx, target);
    Ok(())
}

/// A detached window that is closed gives its tabs back to the main window: closing it lost them.
fn tabs_home(ctx: &Arc<Ctx>, id: &str, win: u64) {
    let tabs = with(|w| w.recovered.iter().find(|x| x.get("id").and_then(|v| v.as_str()) == Some(id)).and_then(|x| x.get("tabs")).and_then(|t| t.as_array()).cloned()).flatten();
    let Some(tabs) = tabs.filter(|t| !t.is_empty()) else { return };
    let ctx = ctx.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = return_tabs(&ctx, win, &tabs).await {
            crate::host::log(&format!("tabs of a closed window: {e}"));
        }
    });
}

fn tab_title(tab: &Value) -> String {
    if let Some(t) = tab.get("title").filter(|v| !super::ui_common::falsy(v)) {
        return js(t);
    }
    let sym = tab.pointer("/workspace/panes/0").filter(|p| !p.is_null()).and_then(|p| p.get("symbol")).filter(|v| !super::ui_common::falsy(v));
    sym.map(js).unwrap_or_else(|| l("ui.06c8ed229746"))
}

/// `detach({tab, tabs, state, monitorSlot})`
async fn detach(ctx: &Arc<Ctx>, p: &Value) -> Result<Value, String> {
    if with(|w| w.windows.len()).unwrap_or(0) >= 8 {
        return Err(l("ui.2039dab3b0f9"));
    }
    let tab_in = wc::field(p, "tab").filter(|v| !super::ui_common::falsy(v)).cloned();
    let tabs_in = wc::field(p, "tabs").filter(|v| !v.is_null()).cloned();
    let first = tab_in.or_else(|| match &tabs_in {
        Some(Value::Array(a)) => a.first().cloned(),
        Some(Value::Object(o)) => o.get("0").cloned(),
        Some(Value::String(s)) => s.chars().next().map(|c| json!(c.to_string())),
        _ => None,
    });
    let tab = validate(first.as_ref())?;
    let tabs = match &tabs_in {
        None => vec![tab.clone()],
        Some(Value::Array(a)) => validate_all(a)?,
        Some(_) => return Err("tabs?.map is not a function".into()),
    };
    let state = wc::field(p, "state").cloned();
    let monitor = wc::field(p, "monitorSlot").cloned();
    let slot = monitor.as_ref().filter(|m| !super::ui_common::falsy(m)).cloned();
    let (ww, wh) = wc::work_area_size(ctx);
    let id = wc::uuid();
    let win = wc::alloc_id();
    let o = json!({"width": 1280f64.min(ww), "height": 850f64.min(wh), "minWidth": 800, "minHeight": 600, "icon": "assets/app.ico",
        "title": format!("Penny Chart {} · {}", ctx.version, tab_title(&tab)), "show": false, "titleBarStyle": "hidden",
        "titleBarOverlay": {"color": "#181818", "symbolColor": "#c1c1c1", "height": 38}, "backgroundColor": "#141414",
        "webPreferences": {"preload": "preload.cjs", "nodeIntegration": false, "contextIsolation": true, "sandbox": true, "backgroundThrottling": false}});
    wc::create(ctx, win, &o, json!({"popups": true}));
    let mut initial = wc::obj(vec![("version", json!(1))]);
    if let Some(a) = tab.get("id") {
        initial.insert("active".into(), a.clone());
    }
    initial.insert("tabs".into(), Value::Array(tabs.clone()));
    if let Some(view) = state.as_ref().filter(|s| !super::ui_common::falsy(s)).and_then(|s| wc::field(s, "view")).filter(|v| !super::ui_common::falsy(v)) {
        initial.insert("view".into(), view.clone());
    }
    let mut c = wc::obj(vec![("id", json!(id)), ("detached", json!(true))]);
    if let Some(m) = &monitor {
        c.insert("monitorSlot".into(), m.clone());
    }
    c.insert("initialState".into(), Value::Object(initial));
    register_window(win, c);
    if slot.is_none() {
        remember(&id, tabs.clone());
    }
    wc::attach_toss(ctx, win);
    wc::attach_broker(ctx, win);
    {
        let id = id.clone();
        let ctx = ctx.clone();
        wc::on(win, "close", move |_| {
            if wc::quitting() {
                return;
            }
            set_ctx(win, "closing", json!(true));
            tabs_home(&ctx, &id, win);
            forget(&id);
        });
    }
    {
        let id = id.clone();
        wc::on(win, "closed", move |_| {
            if !wc::quitting() {
                forget(&id);
            }
        });
    }
    let r: Result<Value, String> = async {
        let q: Vec<(&str, String)> = slot.as_ref().map(|m| vec![("monitor", js(m))]).unwrap_or_default();
        wc::load(ctx, win, "renderer/index.html", &q).await?;
        wc::eval(ctx, win, "window.ready.then(()=>true)").await?;
        let dock = state.as_ref().filter(|s| !super::ui_common::falsy(s)).and_then(|s| wc::field(s, "view")).filter(|v| !super::ui_common::falsy(v)).and_then(|v| wc::field(v, "dockState")).filter(|d| !super::ui_common::falsy(d)).cloned();
        if let (Some(_), Some(d)) = (&slot, dock) {
            wc::eval(ctx, win, "new Promise(resolve=>{const t=setInterval(()=>{if(window.dockWorkspace&&window.grid?.cells().length===4){clearInterval(t);resolve(true);}},100);})").await?;
            wc::eval(ctx, win, &format!("window.dockWorkspace.restore({})", wc::jstr(Some(&d)))).await?;
        }
        if let Some(m) = &slot {
            wc::set_title(ctx, win, &l("ui.6746e16bdcf3"));
            let idx = m.as_f64().filter(|f| f.fract() == 0.0 && *f >= 1.0).map(|f| f as usize - 1);
            if let Some(i) = idx {
                wc::fill_display(ctx, win, i);
            }
        }
        wc::show(ctx, win);
        wc::focus(ctx, win);
        set_ctx(win, "initialState", Value::Null);
        Ok(json!({"id": id}))
    }
    .await;
    if r.is_err() {
        forget(&id);
        wc::destroy(ctx, win);
    }
    r
}

/// `flush()`: the open detached windows' tabs become the recovery file (background's quit).
pub async fn flush(ctx: &Arc<Ctx>) {
    let list: Vec<(u64, Map<String, Value>)> = with(|w| w.windows.clone()).unwrap_or_default();
    let mut snaps = Vec::new();
    for (win, c) in list {
        if !wc::alive(ctx, win) || wc::truthy(c.get("closing")) || wc::truthy(c.get("returned")) || wc::truthy(c.get("panelOnly")) {
            continue;
        }
        let keep = wc::truthy(c.get("detached")) && !wc::truthy(c.get("monitorSlot"));
        let cid = c.get("id").cloned().unwrap_or(Value::Null);
        let r: Result<(), String> = async {
            let state = wc::eval(ctx, win, "window.desktopUI?.save();window.desktopUI?.getState()").await?;
            if keep {
                if let Some(t) = state.get("tabs").and_then(|t| t.as_array()) {
                    snaps.push(json!({"id": cid, "tabs": validate_all(t)?}));
                }
            }
            Ok(())
        }
        .await;
        if r.is_err() && keep {
            if let Some(saved) = with(|w| w.recovered.iter().find(|r| r.get("id") == Some(&cid)).cloned()).flatten() {
                snaps.push(saved);
            }
        }
    }
    with(|w| {
        w.frozen = true;
        w.recovered = snaps;
        save_recovery(w);
    });
}

/// `restore()`: reopens up to 7 saved detached windows, once.
pub async fn restore(ctx: &Arc<Ctx>) {
    let pending = with(|w| {
        if w.restore_started {
            return None;
        }
        w.restore_started = true;
        Some(w.recovered.iter().take(7).cloned().collect::<Vec<_>>())
    })
    .flatten();
    for item in pending.unwrap_or_default() {
        match detach(ctx, &json!({"tabs": item.get("tabs").cloned().unwrap_or(Value::Null)})).await {
            Ok(_) => forget(&item.get("id").map(js).unwrap_or_default()),
            Err(e) => crate::host::log(&format!("{}{e}", l("ui.1c0f40f72c8d"))),
        }
    }
}

/// agent-bridge `runTool` target: the requesting window (`String(webContents.id)===String(windowId)`), panel windows use
/// the main window; no window id = the main window.
pub fn agent_target(ctx: &Ctx, window_id: Option<&Value>) -> Result<u64, String> {
    let main = || wc::root().filter(|r| wc::alive(ctx, *r));
    let requested = match window_id.filter(|v| wc::truthy(Some(v))) {
        Some(v) => {
            let want = js(v);
            let ids: Vec<u64> = match &ctx.app {
                Some(app) => {
                    use tauri::Manager as _;
                    let mut ids: Vec<u64> = app.webview_windows().keys().map(|l| crate::wins::win_id(l)).filter(|id| *id > 0).collect();
                    ids.sort();
                    ids
                }
                None => wc::known_windows(),
            };
            ids.into_iter().find(|id| wc::alive(ctx, *id) && id.to_string() == want)
        }
        None => main(),
    };
    let target = match requested {
        Some(r) if panel_tab(r).is_some() => main(),
        r => r,
    };
    target.ok_or_else(|| l("en103.main.agentBridge.requesterClosed"))
}

// ------------------------------------------------------------------ compass

fn sentiment(ctx: &Ctx) -> Arc<penny_core::sentiment::Sentiment> {
    static S: OnceLock<Arc<penny_core::sentiment::Sentiment>> = OnceLock::new();
    S.get_or_init(|| Arc::new(penny_core::sentiment::Sentiment::new(Some(ctx.user_data.join("market-sentiment.json"))))).clone()
}
fn compass_packs() -> Value {
    Value::Array(
        super::history_packs::packs()
            .iter()
            .filter(|p| ["sp500", "nasdaq100", "dow30", "kospi", "kosdaq"].contains(&p.get("id").and_then(|v| v.as_str()).unwrap_or("")))
            .map(|p| json!({"id": p.get("id"), "name": p.get("name"), "asOf": p.get("asOf"), "symbols": p.get("symbols")}))
            .collect(),
    )
}
/// compass:send-ai file name: `.replace(/[^w.-가-힣]+/g,'_')` (the class is 'w', '.'..'가', '-', '힣')
fn clean_name(s: &str) -> String {
    let ok = |c: char| c == 'w' || ('.'..='\u{AC00}').contains(&c) || c == '-' || c == '\u{D7A3}';
    let mut out = String::new();
    let mut run = false;
    for c in s.chars() {
        if ok(c) {
            out.push(c);
            run = false;
        } else if !run {
            out.push('_');
            run = true;
        }
    }
    out
}
fn switch_page(ctx: &Arc<Ctx>, w: u64, page: &Option<String>) {
    let Some(p) = page else { return };
    let code = format!("window.setCompassPage?window.setCompassPage({0}):(window.__compassPage={0})", wc::s(p));
    if wc::is_loading(ctx, w) {
        let ctx = ctx.clone();
        wc::once(w, "did-finish-load", move |_| wc::eval_detached(&ctx, w, &code));
    } else {
        wc::eval_detached(ctx, w, &code);
    }
}
async fn compass_open(ctx: &Arc<Ctx>, sender: u64, p: &Value) -> Result<Value, String> {
    let page = wc::field(p, "page").and_then(|v| v.as_str()).filter(|s| ["summary", "market", "heatmap", "breadth", "sectors"].contains(s)).map(String::from);
    let front = |ctx: &Arc<Ctx>, w: u64| {
        switch_page(ctx, w, &page);
        wc::restore(ctx, w);
        wc::show(ctx, w);
        wc::focus(ctx, w);
        json!({"id": w})
    };
    if let Some(w) = with(|m| m.compass).flatten().filter(|w| wc::alive(ctx, *w)) {
        return Ok(front(ctx, w));
    }
    let mut provider = "free".to_string();
    if let Ok(v) = wc::eval(ctx, sender, "document.querySelector('#mode')?.value||'free'").await {
        if let Some(m) = v.as_str().filter(|m| *m == "free" || *m == "toss") {
            provider = m.to_string();
        }
    }
    if let Some(w) = with(|m| m.compass).flatten().filter(|w| wc::alive(ctx, *w)) {
        return Ok(front(ctx, w));
    }
    let (ww, wh) = wc::work_area_size(ctx);
    let win = wc::alloc_id();
    let o = json!({"width": 1440f64.min(ww), "height": 980f64.min(wh), "minWidth": 960f64.min(ww), "minHeight": 680f64.min(wh), "resizable": true,
        "minimizable": true, "maximizable": true, "title": format!("Penny Chart {}{}", ctx.version, l("ui.ba3832025bf7")), "icon": super::app_icon::option(ctx),
        "backgroundColor": "#131313", "show": false, "webPreferences": {"preload": "preload.cjs", "contextIsolation": true, "sandbox": true, "nodeIntegration": false}});
    wc::create(ctx, win, &o, json!({"popups": false}));
    with(|m| m.compass = Some(win));
    {
        let ctx2 = ctx.clone();
        wc::once(win, "ready-to-show", move |_| {
            if wc::alive(&ctx2, win) {
                wc::show(&ctx2, win);
            }
        });
    }
    register_window(win, wc::obj(vec![("id", json!(wc::uuid())), ("detached", json!(false)), ("compassOnly", json!(true)), ("provider", json!(provider))]));
    super::fit_window::attach(ctx, win);
    wc::attach_toss(ctx, win);
    wc::attach_broker(ctx, win);
    wc::on(win, "closed", move |_| {
        with(|m| {
            if m.compass == Some(win) {
                m.compass = None;
            }
        });
    });
    if !super::safe_load::load_page(ctx, win, "renderer/compass-window.html", &l("ui.b3875d6d8ec7")).await {
        with(|m| {
            if m.compass == Some(win) {
                m.compass = None;
            }
        });
        return Ok(json!({"id": null, "failed": true}));
    }
    wc::eval(ctx, win, "window.ready").await?;
    switch_page(ctx, win, &page);
    wc::show(ctx, win);
    wc::focus(ctx, win);
    Ok(json!({"id": win}))
}

// ------------------------------------------------------------------ panels

fn panel_back_js(tab: &str, side: Option<&Value>) -> String {
    let t = wc::s(tab);
    match side {
        None => format!("(window.desk?.reloadWatch(),window.dockWorkspace?window.dockWorkspace.returnPanel({t}):window.desk?.selectTab({t}))"),
        Some(s) => format!("(window.desk?.reloadWatch(),window.dockWorkspace?window.dockWorkspace.returnPanel({t},{}):window.desk?.selectTab({t}))", wc::jstr(Some(s))),
    }
}

async fn panel_detach(ctx: &Arc<Ctx>, sender: u64, p: &Value) -> Result<Value, String> {
    let tabv = wc::field(p, "tab").cloned();
    let tab_s = tabv.as_ref().and_then(|v| v.as_str()).map(String::from);
    let custom = super::presentation::current()
        .and_then(|v| v.get("customTabs").and_then(|t| t.as_array()).cloned())
        .unwrap_or_default()
        .iter()
        .any(|t| tabv.is_some() && t.get("id") == tabv.as_ref());
    let known = tab_s.as_deref().is_some_and(|t| PANELS.contains(&t));
    if !known && !custom {
        return Err(l("ui.b597ae06df8a"));
    }
    let tab = tabv.as_ref().map(js).unwrap_or_default();
    if let Some(w) = with(|m| m.subpanels.iter().find(|(t, _)| *t == tab).map(|(_, w)| *w)).flatten() {
        wc::show(ctx, w);
        wc::focus(ctx, w);
        return Ok(json!({"tab": tabv}));
    }
    let width = match tab.as_str() {
        "campus" => 920,
        "backtest" => 720,
        "script" => 640,
        _ => 520,
    };
    let min_w = match tab.as_str() {
        "backtest" => 600,
        "script" => 520,
        "watch" => 300,
        _ => 360,
    };
    let min_h = if tab == "script" || tab == "backtest" { 460 } else { 400 };
    let title = format!("Penny Chart · {}", if tab == "campus" { l("ui.b3875d6d8ec7") } else { tab.clone() });
    let win = wc::alloc_id();
    let o = json!({"width": width, "height": 850, "resizable": true, "minimizable": true, "maximizable": true, "closable": true, "minWidth": min_w,
        "minHeight": min_h, "titleBarStyle": "hidden", "titleBarOverlay": {"color": "#181818", "symbolColor": "#c1c1c1", "height": 38}, "title": title,
        "show": false, "backgroundColor": "#141414",
        "webPreferences": {"preload": "preload.cjs", "contextIsolation": true, "sandbox": true, "nodeIntegration": false, "backgroundThrottling": false}});
    wc::create(ctx, win, &o, json!({"popups": true}));
    let id = wc::uuid();
    let owner = if tab == "backtest" { sender } else { root_win() };
    with(|m| {
        m.owners.insert(win, owner);
        m.panel.insert(win, tab.clone());
    });
    wc::on(win, "closed", move |_| {
        with(|m| m.owners.remove(&win));
    });
    register_window(win, wc::obj(vec![("id", json!(id)), ("detached", json!(true)), ("panelOnly", tabv.clone().unwrap_or(Value::Null)), ("initialState", Value::Null)]));
    with(|m| m.subpanels.push((tab.clone(), win)));
    super::fit_window::attach(ctx, win);
    wc::attach_toss(ctx, win);
    wc::attach_broker(ctx, win);
    {
        let (ctx2, tab2) = (ctx.clone(), tab.clone());
        wc::on(win, "closed", move |_| {
            let attached = with(|m| {
                m.subpanels.retain(|(t, w)| !(*t == tab2 && *w == win));
                m.panel.remove(&win);
                m.attached.remove(&win)
            })
            .unwrap_or(false);
            if wc::quitting() || attached || !wc::alive(&ctx2, owner) {
                return;
            }
            wc::restore(&ctx2, owner);
            wc::show(&ctx2, owner);
            wc::eval_detached(&ctx2, owner, &panel_back_js(&tab2, None));
        });
    }
    let file = if tab == "backtest" {
        "renderer/backtest-window.html"
    } else if ["data", "objects", "alerts", "layers"].contains(&tab.as_str()) {
        "renderer/tool-panel.html"
    } else {
        "renderer/index.html"
    };
    let q = [("panel", tab.clone())];
    match tokio::time::timeout(std::time::Duration::from_secs(12), wc::load(ctx, win, file, &q)).await {
        Ok(r) => r?,
        Err(_) => return Err("Panel file load timeout".into()),
    }
    wc::show(ctx, win);
    match tokio::time::timeout(std::time::Duration::from_secs(15), wc::eval(ctx, win, "window.ready.then(()=>true)")).await {
        Ok(r) => {
            r?;
        }
        Err(_) => return Err("Panel initialize timeout".into()),
    }
    wc::show(ctx, win);
    wc::focus(ctx, win);
    Ok(json!({"id": id, "tab": tabv}))
}

async fn panel_attach(ctx: &Arc<Ctx>, sender: u64, p: &Value) -> Result<Value, String> {
    let Some(tab) = panel_tab(sender) else { return Err(l("ui.8c2d3abe9a3b")) };
    let owner = with(|m| m.owners.get(&sender).copied()).flatten().unwrap_or_else(root_win);
    if !wc::alive(ctx, owner) {
        return Err(l("ui.98616aa6f066"));
    }
    wc::restore(ctx, owner);
    wc::show(ctx, owner);
    let side = wc::field(p, "side").and_then(|v| v.as_str()).filter(|s| *s == "left" || *s == "right").map(|s| json!(s)).unwrap_or(Value::Null);
    wc::eval(ctx, owner, &panel_back_js(&tab, Some(&side))).await?;
    with(|m| {
        m.attached.insert(sender);
        m.subpanels.retain(|(t, _)| *t != tab);
    });
    let ctx2 = ctx.clone();
    let later = async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        if wc::alive(&ctx2, sender) {
            wc::destroy(&ctx2, sender);
        }
    };
    if wc::fake(ctx) {
        tokio::spawn(later);
    } else {
        tauri::async_runtime::spawn(later);
    }
    Ok(json!({"tab": tab}))
}

async fn panel_action(ctx: &Arc<Ctx>, sender: u64, p: &Value) -> Result<Value, String> {
    let tab = context(sender).and_then(|c| c.get("panelOnly").cloned()).unwrap_or(Value::Null);
    let action = wc::field(p, "action").cloned();
    let act_s = action.as_ref().and_then(|v| v.as_str()).unwrap_or("");
    if tab == json!("backtest") {
        let methods = [("backtest-apply", "apply"), ("backtest-source", "snapshot"), ("backtest-layer-state", "layerState"), ("backtest-layer-action", "layerAction")];
        let m = methods.iter().find(|(a, _)| *a == act_s).map(|(_, m)| *m);
        let Some(m) = m.filter(|_| wc::jstr(Some(p)).len() <= 8 * 1024 * 1024) else { return Err(l("ui.a6cd0fd5bbe7")) };
        let owner = with(|w| w.owners.get(&sender).copied()).flatten().unwrap_or(0);
        let payload = wc::field(p, "payload").filter(|v| !super::ui_common::falsy(v)).cloned().unwrap_or_else(|| json!({}));
        return wc::eval(ctx, owner, &format!("window.backtestUI.{m}({})", wc::jstr(Some(&payload)))).await;
    }
    if !tab.as_str().is_some_and(|t| ["script", "data", "objects", "alerts", "layers"].contains(&t)) {
        return Err(l("ui.ac862e81076b"));
    }
    let idv = wc::field(p, "id");
    let id_ok = idv.and_then(|v| v.as_str()).is_some_and(|s| crate::jsutil::len16(s) <= 200);
    if !["script-add", "select", "toggle", "detail", "tool", "remove"].contains(&act_s) || !id_ok {
        return Err(l("ui.a9cdcdb02179"));
    }
    let mut a = wc::obj(vec![("action", json!(act_s)), ("id", idv.cloned().unwrap_or(Value::Null))]);
    if tab == json!("script") && act_s == "script-add" {
        if let Some(item) = wc::field(p, "item") {
            a.insert("item".into(), item.clone());
        }
    }
    let root = root_win();
    let result = wc::eval(ctx, root, &format!("window.dockToolBridge.action({},{})", wc::jstr(Some(&tab)), wc::jstr(Some(&Value::Object(a))))).await?;
    if act_s == "detail" {
        wc::restore(ctx, root);
        wc::show(ctx, root);
    }
    Ok(result)
}

// ------------------------------------------------------------------ channels

async fn run(ctx: &Arc<Ctx>, name: &str, sender: u64, p: Value) -> Result<Option<Value>, String> {
    let sc = || context(sender).unwrap_or_default();
    match name {
        "window:edit-tools" => {
            let hidden = wc::field(&p, "hidden");
            if !hidden.is_some_and(|h| h.is_boolean()) {
                return Err(l("ui.8925ecfaf2a0"));
            }
            let allowed = ["topToolbar", "leftToolbar", "rightToolbar", "headerTools", "workspaceTabs", "panelTabs", "auxTools", "statusBar", "sidePanels"];
            let items = p.as_object().and_then(|o| o.get("items")).filter(|v| !crate::ipc::is_undef(v));
            if let Some(it) = items {
                let ok = it.as_array().is_some_and(|a| a.len() <= 8 && a.iter().all(|k| k.as_str().is_some_and(|k| allowed.contains(&k))));
                if !ok {
                    return Err(l("ui.4edc769fd7aa"));
                }
            }
            let screen = with(|w| {
                let items = match items {
                    None => w.screen.get("items").filter(|v| !super::ui_common::falsy(v)).cloned().unwrap_or_else(|| json!(["panelTabs", "auxTools"])),
                    Some(a) => {
                        let mut seen: Vec<Value> = Vec::new();
                        for k in a.as_array().unwrap() {
                            if !seen.contains(k) {
                                seen.push(k.clone());
                            }
                        }
                        Value::Array(seen)
                    }
                };
                w.screen = json!({"hidden": hidden.cloned(), "items": items});
                (w.screen.clone(), w.windows.iter().map(|(id, _)| *id).collect::<Vec<_>>())
            });
            if let Some((screen, wins)) = screen {
                for w in wins {
                    if wc::alive(ctx, w) && w != sender {
                        wc::send(ctx, w, "window:edit-tools", vec![screen.clone()]);
                    }
                }
            }
            Ok(Some(json!(true)))
        }
        "window:save-state" => {
            let c = sc();
            let tabs = wc::field(&p, "tabs");
            let frozen = with(|w| w.frozen).unwrap_or(false);
            if wc::truthy(c.get("detached"))
                && !wc::truthy(c.get("monitorSlot"))
                && !wc::truthy(c.get("panelOnly"))
                && !wc::truthy(c.get("returned"))
                && !wc::truthy(c.get("closing"))
                && !frozen
            {
                if let Some(a) = tabs.and_then(|t| t.as_array()).filter(|a| a.len() <= 12) {
                    let v = validate_all(a)?;
                    remember(&c.get("id").map(js).unwrap_or_default(), v);
                }
            }
            Ok(Some(json!(true)))
        }
        "window:context" => {
            let mut c = sc();
            c.insert("screenSimplify".into(), with(|w| w.screen.clone()).unwrap_or(Value::Null));
            Ok(Some(Value::Object(c)))
        }
        "window:monitor" => {
            let slot = 2 + with(|w| w.windows.iter().filter(|(_, c)| wc::truthy(c.get("monitorSlot"))).count()).unwrap_or(0);
            let state = wc::field(&p, "state");
            let mut valid = penny_core::layout_store::validate(state).map_err(|e| match e {
                penny_core::layout_store::LayoutError::Key(k) => l(k),
                penny_core::layout_store::LayoutError::Text(t) => t,
            })?;
            let old_active = valid.get("active").cloned();
            let mut new_active = old_active.clone();
            let tabs: Vec<Value> = valid["tabs"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|mut t| {
                    let id = json!(wc::uuid());
                    if t.get("id") == old_active.as_ref() {
                        new_active = Some(id.clone());
                    }
                    t["id"] = id;
                    t
                })
                .collect();
            valid["tabs"] = Value::Array(tabs.clone());
            if let Some(a) = new_active {
                valid["active"] = a;
            }
            let tab = tabs.iter().find(|t| t.get("id") == valid.get("active")).cloned();
            let mut arg = wc::obj(vec![("tabs", Value::Array(tabs))]);
            if let Some(t) = tab {
                arg.insert("tab".into(), t);
            }
            arg.insert("state".into(), valid);
            arg.insert("monitorSlot".into(), json!(slot));
            detach(ctx, &Value::Object(arg)).await.map(Some)
        }
        "compass:history" => {
            if wc::test_mode(ctx) {
                return Ok(Some(json!({"stub": "compass", "req": p})));
            }
            super::compass_history::reader().read_for_page(&p).await.map(Some)
        }
        "compass:history-batch" => {
            if wc::test_mode(ctx) {
                let item = |r: &Value| json!({"ok": true, "data": {"stub": "compass", "req": if super::ui_common::falsy(r) { json!({}) } else { r.clone() }}});
                return Ok(Some(Value::Array(p.as_array().map(|a| a.iter().map(item).collect()).unwrap_or_default())));
            }
            Ok(Some(super::compass_history::reader().read_batch_for_page(&p).await))
        }
        "market:sentiment" => {
            if wc::test_mode(ctx) {
                return Ok(Some(json!({"stub": "sentiment", "req": p})));
            }
            penny_core::sentiment::set_strings(&super::market_common::msgs_json(&["en103.main.sentiment.format"]));
            let force = wc::truthy(wc::field(&p, "force"));
            Ok(Some(sentiment(ctx).load(force).await))
        }
        "compass:send-ai" => {
            if !wc::root_alive(ctx) {
                return Err(l("ui.94a37bbaf1da"));
            }
            let root = root_win();
            let text = wc::field(&p, "text").filter(|v| !super::ui_common::falsy(v)).map(js).unwrap_or_default();
            let clean = crate::jsutil::slice16(&text, 60000);
            if super::ui_common::js_trim(&clean).is_empty() {
                return Err(l("ui.28c4554fc3d5"));
            }
            let image = wc::field(&p, "image").filter(|v| !super::ui_common::falsy(v));
            let files = match image {
                Some(img) => {
                    let data = js(img);
                    let bytes = (crate::jsutil::len16(&data) as f64 * 3.0 / 4.0).floor();
                    let name = wc::field(&p, "name").filter(|v| !super::ui_common::falsy(v)).map(js).unwrap_or_else(|| "compass.png".into());
                    json!({"payload": [{"name": clean_name(&name), "type": "image/png", "size": bytes, "data": data}], "names": [name]})
                }
                None => Value::Null,
            };
            let code = format!("{}{},{}{}", l("ui.0eebc823fb69"), wc::s(&clean), wc::jstr(Some(&files)), l("ui.4d80a0756bcf"));
            let result = wc::eval(ctx, root, &code).await?;
            if wc::is_minimized(ctx, root) {
                wc::restore(ctx, root);
            }
            wc::show(ctx, root);
            wc::focus(ctx, root);
            Ok(Some(json!({"sent": wc::truthy(Some(&result))})))
        }
        "compass:context" => {
            let provider = sc().get("provider").filter(|v| !super::ui_common::falsy(v)).cloned().unwrap_or_else(|| json!("free"));
            Ok(Some(json!({"version": ctx.version, "provider": provider, "packs": compass_packs()})))
        }
        "compass:open-options" => {
            if !wc::root_alive(ctx) {
                return Err(l("ui.94a37bbaf1da"));
            }
            let root = root_win();
            if wc::is_minimized(ctx, root) {
                wc::restore(ctx, root);
            }
            wc::show(ctx, root);
            wc::focus(ctx, root);
            wc::eval(ctx, root, "window.optionsTabs?.open('compass')").await?;
            Ok(Some(json!({"opened": true})))
        }
        "compass:open" => compass_open(ctx, sender, &p).await.map(Some),
        "panel:detach" => panel_detach(ctx, sender, &p).await.map(Some),
        "panel:attach" => panel_attach(ctx, sender, &p).await.map(Some),
        "panel:conversation" => {
            if sc().get("panelOnly") != Some(&json!("ai")) {
                return Err(l("ui.287dd4173b3f"));
            }
            let key_ok = wc::field(&p, "key").and_then(|k| k.as_str()).is_some_and(|k| crate::jsutil::len16(k) <= 100);
            let arrays = wc::field(&p, "messages").is_some_and(|v| v.is_array()) && wc::field(&p, "history").is_some_and(|v| v.is_array());
            if !key_ok || !arrays || wc::jstr(Some(&p)).len() > 1024 * 1024 {
                return Err(l("ui.ff1abbf17d4b"));
            }
            wc::eval(ctx, root_win(), &format!("window.aiPanel.importConversation({})", wc::jstr(Some(&p)))).await.map(Some)
        }
        "panel:snapshot" => {
            let tab = sc().get("panelOnly").cloned().unwrap_or(Value::Null);
            if tab == json!("backtest") {
                let owner = with(|w| w.owners.get(&sender).copied()).flatten().unwrap_or(0);
                return wc::eval(ctx, owner, "window.backtestUI.snapshot()").await.map(Some);
            }
            if !tab.as_str().is_some_and(|t| ["data", "objects", "alerts", "layers", "ai"].contains(&t)) {
                return Err(l("ui.ac862e81076b"));
            }
            wc::eval(ctx, root_win(), &format!("window.dockToolBridge.snapshot({})", wc::jstr(Some(&tab)))).await.map(Some)
        }
        "panel:action" => panel_action(ctx, sender, &p).await.map(Some),
        "panel:open-symbol" => {
            let sym = wc::field(&p, "symbol").map(js).unwrap_or_else(|| "undefined".into());
            let n = sym.chars().count();
            if !((1..=20).contains(&n) && sym.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.' || c == '-')) {
                return Err(l("ui.853cf6587071"));
            }
            let root = root_win();
            wc::eval(ctx, root, &format!("window.openChartSymbol({})", wc::jstr(Some(&p)))).await?;
            wc::show(ctx, root);
            Ok(Some(json!(true)))
        }
        "window:detach" => detach(ctx, &p).await.map(Some),
        "window:reattach-all" => {
            let list: Vec<(u64, Map<String, Value>)> = with(|w| w.windows.clone()).unwrap_or_default();
            let detached: Vec<(u64, Map<String, Value>)> = list.into_iter().filter(|(w, c)| wc::truthy(c.get("detached")) && wc::alive(ctx, *w)).collect();
            let charts: Vec<&(u64, Map<String, Value>)> = detached.iter().filter(|(_, c)| !wc::truthy(c.get("panelOnly"))).collect();
            let mut tabs = Vec::new();
            for (w, _) in &charts {
                let state = wc::eval(ctx, *w, "window.desktopUI?.save();window.desktopUI?.getState()").await?;
                let Some(t) = state.get("tabs").filter(|t| !super::ui_common::falsy(t)) else { return Err(l("ui.c1a38f9fed61")) };
                let arr = t.as_array().cloned().ok_or("state.tabs.map is not a function")?;
                tabs.extend(validate_all(&arr)?);
            }
            if let Some((first, _)) = charts.first() {
                return_tabs(ctx, *first, &tabs).await?;
            }
            for (w, c) in &charts {
                set_ctx(*w, "returned", json!(true));
                set_ctx(*w, "closing", json!(true));
                forget(&c.get("id").map(js).unwrap_or_default());
                wc::destroy(ctx, *w);
            }
            for (w, c) in &detached {
                if wc::truthy(c.get("panelOnly")) {
                    wc::close(ctx, *w);
                }
            }
            let live: Vec<(u64, Map<String, Value>)> = with(|w| w.windows.clone()).unwrap_or_default();
            with(|m| {
                m.recovered.retain(|item| {
                    live.iter().any(|(w, c)| wc::alive(ctx, *w) && !wc::truthy(c.get("closing")) && !wc::truthy(c.get("returned")) && c.get("id") == item.get("id"))
                });
                save_recovery(m);
            });
            Ok(Some(json!({"count": detached.len()})))
        }
        "window:reattach" => {
            if !wc::truthy(sc().get("detached")) {
                return Err(l("ui.61428c6a0112"));
            }
            let tabs = wc::field(&p, "tabs").and_then(|t| t.as_array()).filter(|a| a.len() <= 12).cloned().ok_or_else(|| l("ui.497585ded9eb"))?;
            let v = validate_all(&tabs)?;
            return_tabs(ctx, sender, &v).await?;
            set_ctx(sender, "returned", json!(true));
            forget(&sc().get("id").map(js).unwrap_or_default());
            wc::destroy(ctx, sender);
            Ok(Some(json!({"returned": true})))
        }
        _ => Err("unknown channel".into()),
    }
}

const CHANNELS: [&str; 20] = [
    "window:edit-tools",
    "window:save-state",
    "window:context",
    "window:monitor",
    "compass:history",
    "compass:history-batch",
    "market:sentiment",
    "compass:send-ai",
    "compass:context",
    "compass:open-options",
    "compass:open",
    "panel:detach",
    "panel:attach",
    "panel:conversation",
    "panel:snapshot",
    "panel:action",
    "panel:open-symbol",
    "window:detach",
    "window:reattach-all",
    "window:reattach",
];

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() {
        // background.rs: host window ids, `openalgoAuxiliary || openalgoPanel`, `app.openalgoWindowState.flush()`
        super::background::set_window_alloc(Box::new(wc::alloc_id));
        super::background::set_is_auxiliary(Box::new(|w| is_auxiliary(w) || panel_tab(w).is_some()));
        let c2 = ctx.clone();
        super::background::set_flush_window_state(Arc::new(move || {
            let c = c2.clone();
            Box::pin(async move { flush(&c).await })
        }));
        super::trading_agents_window::set_window_alloc(Box::new(wc::alloc_id));
    }
    for name in CHANNELS {
        r.handle(name, move |c| async move {
            let p = match wc::arg(&c, 0) {
                Some(v) if !super::ui_common::falsy(&v) => v,
                _ => json!({}),
            };
            let known = wc::alive(&c.ctx, c.win) && with(|w| w.windows.iter().any(|(id, _)| *id == c.win)).unwrap_or(false);
            let res = if known { run(&c.ctx, name, c.win, p).await } else { Err(l("ui.0fa5ab722cd7")) };
            Ok(match res {
                Ok(Some(d)) if crate::ipc::raw_text(&d).is_some() => crate::ipc::ok_envelope(d, crate::ipc::wrap),
                res => wc::envelope(res),
            })
        });
    }
    // sidecar stand-in (hosted/window-manager.cjs): registerWindows(root) / app.openalgoWindowState.flush / restore
    r.handle("__win:root", |c| async move {
        let id = wc::arg(&c, 0).and_then(|v| v.as_u64()).unwrap_or(0);
        let options = wc::arg(&c, 1).unwrap_or_else(|| {
            json!({"backgroundColor": "#141414", "titleBarOverlay": {"color": "#181818", "symbolColor": "#c1c1c1", "height": 38}})
        });
        wc::adopt(id, &options);
        set_root(&c.ctx, id);
        Ok(json!(true))
    });
    r.handle("__win:flush", |c| async move {
        if wc::truthy(wc::arg(&c, 0).as_ref().and_then(|o| wc::field(o, "quitting"))) {
            wc::set_quitting(true);
        }
        flush(&c.ctx).await;
        Ok(json!(true))
    });
    r.handle("__win:restore", |c| async move {
        restore(&c.ctx).await;
        Ok(json!(true))
    });
    r.handle("__win:agent-target", |c| async move {
        Ok(match agent_target(&c.ctx, wc::arg(&c, 0).as_ref()) {
            Ok(id) => json!({"ok": true, "data": id}),
            Err(m) => json!({"ok": false, "error": {"message": m}}),
        })
    });
}
