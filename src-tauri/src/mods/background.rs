//! Port of `background.cjs` (tray, close-to-tray choice, keep-alive, quitting state, alarms) plus the quit sequence that
//! main.cjs / `app.openalgoBackground.quit()` ran, and gpu-safe.cjs `relaunch()`.
//! Difference: where the JS called `app.relaunch(); app.exit(0)` / `app.exit(0)` (gpu-safe, history:location-set, closed unlock
//! window) the callers use [`restart`] / [`quit`]: the full quit order also saves the open windows. A bare Tauri `app.exit`
//! still runs the order, without the window-state flush ([`exiting`]).
//!
//! Channels (all `{ok:true,data}` / `{ok:false,error:{message}}`): `window:render-visibility`, `app:background-state`,
//! `app:hide-background`, `app:reopen`, `app:quit`, `flow:history`, `alerts:notify`; send `app:close-choice` (from the close
//! dialog window). Events: `window:render-visibility` (to one window), `flow:alert` (to every window).
//! Files: `flow-history.json` (through `flow_history::FlowHistory`), `closeChoice` through `app_preferences::save`.
//!
//! Host surface (what main.rs / the window agent call, see the report):
//! - `start(ctx, enabled, test)` = `registerBackground(preferences, {enabled, test})` after the first window: builds the tray.
//! - `on_close_requested(win) -> bool`: true = the background took the close over (do not close the window).
//! - `window_event(win)`: a window was shown / hidden / minimized / restored / finished loading (sends the visibility).
//! - `keep_alive()`, `quitting()`, `open()`, `quit()`, `restart()`, `quit_sequence(&ctx)` (awaited once; main.rs on exit).
//! - `set_window_alloc`, `set_is_auxiliary` (`openalgoAuxiliary` / `openalgoPanel`), `set_flush_window_state`
//!   (`app.openalgoWindowState.flush`).
//! Internal channels `__bg:*` let the sidecar stand-in (`rust-host/hosted/background.cjs`) forward its windows' events.
//!
//! Known differences: `new FlowHistory(file)` failing (bad JSON) does not stop the start; `flow:history` / flow alerts
//! then return that error. Windows are the host's `w<id>` webviews (hidden worker webviews such as the social-feed workers
//! are not counted nor shown by the tray). `setBackgroundThrottling(false)` has no WebView2 call here
//! (STAGE10-TODO(win): toss_stream throttle impl). The `dialog.showMessageBox` fallback of `askClose` is dead code in the JS
//! (askRenderer never resolves null) and is not ported. The tray icon is not resized to 20x20 (Windows scales it).
//! Toasts have no icon (WinRT toasts take no .ico; the shortcut's icon is used).
//!
//! Test seams (only `PENNY_S10_TEST=1` in the headless harness): `__test:bg` sets fake windows, preferences, the start
//! options and reads keepAlive / quitting.
use super::main_locale::l;
use crate::ipc::{undef, Ctx, Router};
use crate::jsutil::{js_string, slice16};
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::Manager as _;

type BoxFut<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;
type Flush = Arc<dyn Fn() -> BoxFut<()> + Send + Sync>;

struct Bg {
    ctx: Arc<Ctx>,
    enabled: AtomicBool,
    test: AtomicBool,
    quitting: AtomicBool,
    asking: AtomicBool,
    tray: Mutex<Option<tauri::tray::TrayIcon>>,
    deliveries: Mutex<(VecDeque<String>, HashSet<String>)>,
    flow: Mutex<Result<super::flow_history::FlowHistory, String>>,
    modal: Mutex<Option<(u64, tokio::sync::oneshot::Sender<(String, bool)>)>>,
    // harness only
    fake: Mutex<Option<Fake>>,
}
#[derive(Default)]
struct Fake {
    windows: Vec<(u64, bool, bool)>, // id, visible, minimized
    prefs: Option<Value>,
}

static BG: OnceLock<Arc<Bg>> = OnceLock::new();
static RELAUNCH: AtomicBool = AtomicBool::new(false);
static QUIT_STARTED: AtomicBool = AtomicBool::new(false);
static QUIT_ONCE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
type Alloc = Box<dyn Fn() -> u64 + Send + Sync>;
static ALLOC: OnceLock<Alloc> = OnceLock::new();
static IS_AUX: OnceLock<Box<dyn Fn(u64) -> bool + Send + Sync>> = OnceLock::new();
static FLUSH: OnceLock<Flush> = OnceLock::new();
const TRAY_ID: &str = "penny-background";

fn bg() -> Option<Arc<Bg>> {
    BG.get().cloned()
}
fn test_env() -> bool {
    crate::mods::dev_control::ENABLED && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1")
}
fn harness(b: &Bg) -> bool {
    b.ctx.app.is_none()
}

/// The host's window id counter (the close dialog is a host window like any other).
pub fn set_window_alloc(f: Alloc) {
    let _ = ALLOC.set(f);
}
fn alloc_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(9500);
    match ALLOC.get() {
        Some(f) => f(),
        None => NEXT.fetch_add(1, Ordering::SeqCst),
    }
}
/// `w.openalgoAuxiliary || w.openalgoPanel` (screener / detached panel windows just close).
pub fn set_is_auxiliary(f: Box<dyn Fn(u64) -> bool + Send + Sync>) {
    let _ = IS_AUX.set(f);
}
/// `app.openalgoWindowState.flush()` (window-manager), awaited first in the quit sequence.
pub fn set_flush_window_state(f: Flush) {
    let _ = FLUSH.set(f);
}

// ---------------------------------------------------------------- small JS helpers

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(v) => !crate::ipc::is_undef(v),
    }
}
fn get<'a>(p: &'a Value, k: &str) -> Option<&'a Value> {
    p.as_object().and_then(|o| o.get(k)).filter(|v| !crate::ipc::is_undef(v))
}
/// `String(x||dflt)`
fn str_or(v: Option<&Value>, dflt: impl FnOnce() -> String) -> String {
    if truthy(v) {
        js_string(v.unwrap())
    } else {
        dflt()
    }
}
/// `[a,b,...].join('|')`: null / undefined become ''.
fn join_key(parts: &[Option<&Value>]) -> String {
    parts.iter().map(|v| match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_string(v),
    }).collect::<Vec<_>>().join("|")
}
fn to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => *b as u8 as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse().unwrap_or(f64::NAN)
            }
        }
        _ => f64::NAN,
    }
}
fn ko_locale(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "∞".into() } else { "-∞".into() }
    } else {
        super::discord_alerts::ko_number(f)
    }
}

// ---------------------------------------------------------------- preferences / windows

fn prefs(b: &Bg) -> Value {
    if let Some(p) = b.fake.lock().unwrap().as_ref().and_then(|f| f.prefs.clone()) {
        return p;
    }
    super::app_preferences::get()
}
fn window(b: &Bg, win: u64) -> Option<tauri::WebviewWindow> {
    b.ctx.app.as_ref()?.get_webview_window(&crate::wins::label(win))
}
/// Every host window (`w<id>`), oldest first.
fn window_ids(b: &Bg) -> Vec<u64> {
    if harness(b) {
        return b.fake.lock().unwrap().as_ref().map(|f| f.windows.iter().map(|w| w.0).collect()).unwrap_or_default();
    }
    let Some(app) = b.ctx.app.as_ref() else { return vec![] };
    let mut ids: Vec<u64> = app.webview_windows().keys().map(|l| crate::wins::win_id(l)).filter(|id| *id > 0).collect();
    ids.sort();
    ids
}
fn known(b: &Bg, win: u64) -> bool {
    window_ids(b).contains(&win)
}
/// (isVisible, isMinimized)
fn shown(b: &Bg, win: u64) -> (bool, bool) {
    if harness(b) {
        return b.fake.lock().unwrap().as_ref().and_then(|f| f.windows.iter().find(|w| w.0 == win).map(|w| (w.1, w.2))).unwrap_or((false, false));
    }
    match window(b, win) {
        Some(w) => (w.is_visible().unwrap_or(false), w.is_minimized().unwrap_or(false)),
        None => (false, false),
    }
}
fn visibility(b: &Bg, win: u64) -> Value {
    let (v, m) = shown(b, win);
    let min = super::security::minimize();
    json!({"visible": v && !min, "minimized": m || min})
}
fn send_visibility(b: &Bg, win: u64) {
    if known(b, win) {
        b.ctx.emit(win, "window:render-visibility", vec![visibility(b, win)]);
    }
}
fn is_main(b: &Bg, win: u64) -> bool {
    if IS_AUX.get().is_some_and(|f| f(win)) {
        return false;
    }
    window(b, win).and_then(|w| w.url().ok()).is_some_and(|u| u.as_str().contains("index.html"))
}
async fn eval(win: u64, code: &str) -> Result<Value, String> {
    let b = bg().ok_or("no background")?;
    let app = b.ctx.app.as_ref().ok_or("no host")?;
    let h = crate::host::host(app).ok_or("no host")?;
    match crate::wins::eval(&h, &json!({"win": win, "code": code})).await {
        Ok(Value::String(s)) => Ok(serde_json::from_str::<Value>(&s).map(crate::ipc::unwrap).unwrap_or(Value::Null)),
        Ok(v) => Ok(v),
        Err(e) => Err(e.get("message").map(js_string).unwrap_or_else(|| e.to_string())),
    }
}

// ---------------------------------------------------------------- state / open / hide

fn state_of(b: &Bg) -> Value {
    let p = prefs(b);
    let enabled = if b.enabled.load(Ordering::SeqCst) { p.get("backgroundOnClose").cloned().unwrap_or(undef()) } else { json!(false) };
    let ids = window_ids(b);
    let hidden = ids.iter().filter(|id| !shown(b, **id).0).count();
    json!({"enabled": enabled, "quitting": b.quitting.load(Ordering::SeqCst), "tray": b.tray.lock().unwrap().is_some(),
        "windows": ids.len(), "hidden": hidden, "notifications": b.deliveries.lock().unwrap().0.len(), "version": b.ctx.version})
}
/// `app:background-state`
pub fn state() -> Value {
    bg().map(|b| state_of(&b)).unwrap_or(Value::Null)
}
/// `app.openalgoBackground.quitting`
pub fn quitting() -> bool {
    bg().is_some_and(|b| b.quitting.load(Ordering::SeqCst))
}
/// `keepAlive()`: window-all-closed does not quit (toss_stream throttling reads it too).
pub fn keep_alive() -> bool {
    bg().is_some_and(|b| b.enabled.load(Ordering::SeqCst) && !b.quitting.load(Ordering::SeqCst) && truthy(prefs(&b).get("backgroundOnClose")))
}

/// `open()`: shows every window again (tray click, second instance).
pub fn open() {
    let Some(b) = bg() else { return };
    if b.quitting.load(Ordering::SeqCst) {
        return;
    }
    if harness(&b) {
        // fake windows of the contract test: restore() + show()
        if let Some(f) = b.fake.lock().unwrap().as_mut() {
            for w in f.windows.iter_mut() {
                w.1 = true;
                w.2 = false;
            }
        }
        return;
    }
    let modal = b.modal.lock().unwrap().as_ref().map(|m| m.0);
    let ids: Vec<u64> = window_ids(&b).into_iter().filter(|id| Some(*id) != modal).collect();
    for id in &ids {
        if let Some(w) = window(&b, *id) {
            if w.is_minimized().unwrap_or(false) {
                let _ = w.unminimize();
            }
            let _ = w.show();
            send_visibility(&b, *id);
        }
    }
    if let Some(w) = ids.first().and_then(|id| window(&b, *id)) {
        let _ = w.set_focus();
    }
}

fn hide_to_background(b: &Bg, win: u64) -> bool {
    if b.tray.lock().unwrap().is_none() {
        return false;
    }
    let Some(w) = window(b, win) else { return false };
    tauri::async_runtime::spawn(async move {
        let _ = eval(win, "window.desktopUI?.save()").await;
    });
    let _ = w.hide();
    send_visibility(b, win);
    true
}

// ---------------------------------------------------------------- tray

fn tray_tooltip(version: &str) -> String {
    format!("Penny Chart {version}{}", l("ui.4cca0c366fe8"))
}

fn tray_menu(a: &tauri::AppHandle, version: &str) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    Menu::with_items(
        a,
        &[
            &MenuItem::with_id(a, "bg-title", format!("Penny Chart {version}"), false, None::<&str>)?,
            &MenuItem::with_id(a, "bg-open", l("ui.5130e31ce781"), true, None::<&str>)?,
            &MenuItem::with_id(a, "bg-history", l("ui.61a25b6e558a"), true, None::<&str>)?,
            &PredefinedMenuItem::separator(a)?,
            &MenuItem::with_id(a, "bg-quit", l("ui.985d058ce809"), true, None::<&str>)?,
        ],
    )
}

/// JS `rebuild()` (preferences.onChange): the tooltip and the menu again, in the current language.
fn rebuild_tray(b: &Arc<Bg>) {
    let Some(app) = b.ctx.app.clone() else { return };
    if b.tray.lock().unwrap().is_none() {
        return;
    }
    let version = b.ctx.version.clone();
    let b2 = b.clone();
    let a2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(t) = b2.tray.lock().unwrap().clone() else { return };
        let r = (|| -> tauri::Result<()> {
            t.set_tooltip(Some(tray_tooltip(&version)))?;
            t.set_menu(Some(tray_menu(&a2, &version)?))
        })();
        if let Err(e) = r {
            crate::host::log(&format!("tray: {e}"));
        }
    });
}

fn build_tray(b: &Arc<Bg>) -> Result<(), String> {
    let Some(app) = b.ctx.app.clone() else { return Ok(()) };
    let icon = tauri::image::Image::from_path(b.ctx.root.join("assets").join("app.ico")).map_err(|_| l("ui.4ba2e98f4c1c"))?;
    let version = b.ctx.version.clone();
    let b2 = b.clone();
    let a2 = app.clone();
    app.run_on_main_thread(move || {
        let r = (|| -> tauri::Result<tauri::tray::TrayIcon> {
            let menu = tray_menu(&a2, &version)?;
            tauri::tray::TrayIconBuilder::with_id(TRAY_ID)
                .icon(icon)
                .tooltip(tray_tooltip(&version))
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|_app, ev| match ev.id().as_ref() {
                    "bg-open" => open(),
                    "bg-history" => {
                        open();
                        if let Some(first) = bg().and_then(|b| window_ids(&b).first().copied()) {
                            tauri::async_runtime::spawn(async move {
                                let _ = eval(first, "document.querySelector(\"#openHistory\").click()").await;
                            });
                        }
                    }
                    "bg-quit" => quit(),
                    _ => {}
                })
                .on_tray_icon_event(|_t, ev| {
                    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
                    match ev {
                        TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } | TrayIconEvent::DoubleClick { .. } => open(),
                        _ => {}
                    }
                })
                .build(&a2)
        })();
        match r {
            Ok(t) => *b2.tray.lock().unwrap() = Some(t),
            Err(e) => crate::host::log(&format!("tray: {e}")),
        }
    })
    .map_err(|e| e.to_string())
}

/// `registerBackground(preferences, {enabled, test})`: options and the tray (main.rs after the first window).
pub fn start(enabled: bool, test: bool) {
    let Some(b) = bg() else { return };
    b.enabled.store(enabled, Ordering::SeqCst);
    b.test.store(test, Ordering::SeqCst);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if enabled && !ONCE.swap(true, Ordering::SeqCst) {
        if let Err(e) = build_tray(&b) {
            crate::host::log(&format!("background: {e}"));
        }
    }
}

/// A window was shown / hidden / minimized / restored or finished loading (Tauri has no show/hide events: the caller of
/// show()/hide() reports it).
pub fn window_event(win: u64) {
    if let Some(b) = bg() {
        send_visibility(&b, win);
    }
}

// ---------------------------------------------------------------- close dialog

/// `w.on('close')`: true = the background handles it (the window stays).
pub fn on_close_requested(win: u64) -> bool {
    let Some(b) = bg() else { return false };
    if !b.enabled.load(Ordering::SeqCst) || b.quitting.load(Ordering::SeqCst) || !is_main(&b, win) || !truthy(prefs(&b).get("backgroundOnClose")) {
        return false;
    }
    tauri::async_runtime::spawn(ask_close(win));
    true
}

async fn ask_close(win: u64) {
    let Some(b) = bg() else { return };
    if b.asking.swap(true, Ordering::SeqCst) {
        if let Some(w) = window(&b, win) {
            let _ = w.show();
            let _ = w.set_focus();
        }
        return;
    }
    let run = async {
        if b.test.load(Ordering::SeqCst) {
            hide_to_background(&b, win);
            return;
        }
        let saved = str_or(prefs(&b).get("closeChoice"), || "ask".into());
        let (choice, remember) = if saved != "ask" { (saved.clone(), false) } else { ask_renderer(&b, win).await };
        if remember && saved == "ask" && (choice == "quit" || choice == "background") {
            if let Err(e) = super::app_preferences::save(&json!({"closeChoice": choice})) {
                crate::host::log(&format!("closeChoice: {e}"));
            }
        }
        if choice == "quit" || (choice == "background" && !hide_to_background(&b, win)) {
            quit();
        }
    };
    run.await;
    b.asking.store(false, Ordering::SeqCst);
}

fn finish_modal(id: u64, answer: (String, bool)) {
    let Some(b) = bg() else { return };
    let tx = {
        let mut g = b.modal.lock().unwrap();
        if g.as_ref().is_some_and(|m| m.0 == id) {
            g.take().map(|m| m.1)
        } else {
            None
        }
    };
    if let Some(tx) = tx {
        let _ = tx.send(answer);
        if let Some(w) = window(&b, id) {
            let _ = w.destroy();
        }
    }
}

const FIT_JS: &str = "new Promise(r=>{let n=0;const go=()=>{const c=document.querySelector('#closeDialog .cd-card');if(!c&&n++<80)return setTimeout(go,25);document.documentElement.dataset.solid='';if(!c)return r(null);requestAnimationFrame(()=>requestAnimationFrame(()=>{const b=c.getBoundingClientRect();r([Math.ceil(b.width),Math.ceil(b.height)]);}));};go();})";
const LOADED_JS: &str = "new Promise(r=>{if(document.readyState==='complete')r(true);else addEventListener('load',()=>r(true),{once:true});})";

/// `askRenderer(w)`: the themed close dialog (`renderer/close-window.html`) as a frameless owned window.
async fn ask_renderer(b: &Arc<Bg>, win: u64) -> (String, bool) {
    let cancel = || ("cancel".to_string(), false);
    let Some(app) = b.ctx.app.clone() else { return cancel() };
    let Some(h) = crate::host::host(&app) else { return cancel() };
    if window(b, win).is_none() {
        return cancel();
    }
    let solid = super::error_log::gpu_on();
    let id = alloc_id();
    let (tx, rx) = tokio::sync::oneshot::channel();
    *b.modal.lock().unwrap() = Some((id, tx));
    let o = json!({"parent": win, "modal": true, "width": 500, "height": 570, "resizable": false, "frame": false, "transparent": !solid,
        "backgroundColor": if solid { "#171717" } else { "#00000000" }, "hasShadow": false, "show": false,
        "webPreferences": {"preload": "preload.cjs", "contextIsolation": true, "sandbox": true, "nodeIntegration": false}});
    let made = crate::wins::create(&h, json!({"win": id, "file": "renderer/close-window.html", "preload": "preload.cjs", "options": o})).await;
    if made.is_err() {
        finish_modal(id, cancel());
        return rx.await.unwrap_or_else(|_| cancel());
    }
    if let Some(w) = window(b, id) {
        w.on_window_event(move |ev| match ev {
            tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => finish_modal(id, ("cancel".into(), false)),
            _ => {}
        });
    }
    let b2 = b.clone();
    tauri::async_runtime::spawn(async move {
        let ok = eval(id, LOADED_JS).await.is_ok();
        if !ok {
            return finish_modal(id, ("cancel".into(), false));
        }
        if solid {
            if let Ok(Value::Array(s)) = eval(id, FIT_JS).await {
                if let (Some(w), Some(sw), Some(sh)) = (window(&b2, id), s.first().and_then(Value::as_f64), s.get(1).and_then(Value::as_f64)) {
                    let k = w.scale_factor().unwrap_or(1.0);
                    if let (Ok(p), Ok(z)) = (w.outer_position(), w.outer_size()) {
                        let (x, y, bw, bh) = (p.x as f64 / k, p.y as f64 / k, z.width as f64 / k, z.height as f64 / k);
                        let _ = w.set_position(tauri::LogicalPosition::new((x + (bw - sw) / 2.0).round(), (y + (bh - sh) / 2.0).round()));
                        let _ = w.set_size(tauri::LogicalSize::new(sw, sh));
                    }
                }
            }
        }
        if let Some(w) = window(&b2, id) {
            let _ = w.show();
            let _ = w.set_focus();
        }
    });
    rx.await.unwrap_or_else(|_| cancel())
}

// ---------------------------------------------------------------- quit

/// `quit()`: runs the quit sequence once, then ends the app (relaunching when `restart()` asked for it).
pub fn quit() {
    let Some(b) = bg() else { return };
    b.quitting.store(true, Ordering::SeqCst);
    crate::host::set_app_quitting(true);
    if QUIT_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let ctx = b.ctx.clone();
    tauri::async_runtime::spawn(async move {
        quit_sequence(&ctx).await;
        exit_app(&ctx);
    });
}
fn exit_app(ctx: &Ctx) {
    let Some(app) = &ctx.app else { return };
    if RELAUNCH.load(Ordering::SeqCst) {
        // main.rs starts the new host at RunEvent::Exit (PENNY_RELAUNCH_WAIT), as Electron's app.relaunch()
        crate::ops::RELAUNCH.store(true, Ordering::SeqCst);
    }
    app.exit(0);
}
/// `app.relaunch(); app.openalgoBackground.quit()` (security restart hook, transfer:restart, vault:relaunch).
pub fn restart() {
    RELAUNCH.store(true, Ordering::SeqCst);
    quit();
}
static EXITING: AtomicBool = AtomicBool::new(false);
/// `RunEvent::Exit` (main thread blocked from here on): a quit sequence that starts now skips the window-state flush, as
/// Electron's `app.exit()` did.
pub fn exiting() {
    EXITING.store(true, Ordering::SeqCst);
}
/// `app.openalgoStopBackground()` (toss-backend timers, downloads, sockets); transfer calls it before an import.
pub async fn stop_background() {
    super::toss_backend::stop_background().await;
}

async fn step<F: std::future::Future<Output = ()>>(name: &str, f: F) {
    if tokio::time::timeout(Duration::from_secs(5), f).await.is_err() {
        crate::host::log(&format!("quit: {name} timed out"));
    }
}

/// Everything that ran between `quit()` and the process end in the JS app, in the same order:
/// quitting flags -> window-state flush -> openalgoStopBackground -> before-quit (lan-sync server, TradingAgents runs,
/// social-feed workers) -> will-quit (notifications, tray, updater timers, agent-bridge). Runs once; later callers wait
/// for the first run. main.rs: await it (block_on) at `RunEvent::Exit` too, for exits that did not start here.
pub async fn quit_sequence(ctx: &Arc<Ctx>) {
    QUIT_ONCE
        .get_or_init(|| async {
            if let Some(b) = bg() {
                b.quitting.store(true, Ordering::SeqCst);
            }
            crate::host::set_app_quitting(true);
            super::toss_backend::set_quitting(true);
            if let Some(h) = ctx.app.as_ref().and_then(crate::host::host) {
                h.quitting.store(true, Ordering::SeqCst);
            }
            if let Some(f) = FLUSH.get().filter(|_| !EXITING.load(Ordering::SeqCst)) {
                step("window state", f()).await;
            }
            step("stop background", stop_background()).await;
            // before-quit
            step("lan-sync", super::lan_sync::before_quit()).await;
            super::trading_agents_window::cancel_all();
            super::social_feed::dispose(ctx);
            // will-quit
            crate::host::toast::close_all();
            if let Some(b) = bg() {
                let t = b.tray.lock().unwrap().take();
                if let (Some(t), Some(app)) = (t, ctx.app.as_ref()) {
                    let _ = t.set_visible(false);
                    let _ = app.remove_tray_by_id(TRAY_ID);
                }
            }
            super::updater::will_quit();
            super::agent_bridge::shutdown();
        })
        .await;
}

// ---------------------------------------------------------------- alerts

fn notify_click(win: u64) -> crate::host::toast::OnClick {
    Arc::new(move || {
        let Some(b) = bg() else { return };
        match window(&b, win) {
            Some(w) => {
                if w.is_minimized().unwrap_or(false) {
                    let _ = w.unminimize();
                }
                let _ = w.show();
                let _ = w.set_focus();
                send_visibility(&b, win);
            }
            None => open(),
        }
    })
}

async fn alerts_notify(b: Arc<Bg>, win: u64, payload: Value) -> Result<Value, String> {
    if !known(&b, win) {
        return Err(l("ui.694aab2b3a91"));
    }
    let mut payload = payload;
    let symbol = slice16(&str_or(get(&payload, "symbol"), String::new), 30);
    let title = slice16(&str_or(get(&payload, "title"), || l("ui.df2fd8c0c4e1")), 160);
    let sym_v = json!(symbol);
    let key = join_key(&[get(&payload, "provider"), get(&payload, "alertId"), Some(&sym_v), get(&payload, "interval"), get(&payload, "fingerprint"), get(&payload, "time")]);
    let flow = get(&payload, "interval").and_then(Value::as_str) == Some("flow");
    if flow {
        let saved = {
            let mut f = b.flow.lock().unwrap();
            let fh = f.as_mut().map_err(|e| e.clone())?;
            fh.append(Some(&payload), None)?
        };
        if saved.get("added") != Some(&Value::Bool(true)) {
            return Ok(json!({"delivered": false, "duplicate": true}));
        }
        let row = saved.get("row").cloned().unwrap_or(Value::Null);
        if let Value::Object(o) = &mut payload {
            o.insert("historyId".into(), row.get("id").cloned().unwrap_or(undef()));
        }
        for w in window_ids(&b) {
            b.ctx.emit(w, "flow:alert", vec![row.clone()]);
        }
    }
    {
        let mut d = b.deliveries.lock().unwrap();
        if d.1.contains(&key) {
            return Ok(json!({"delivered": false, "duplicate": true}));
        }
        d.0.push_back(key.clone());
        d.1.insert(key);
        while d.0.len() > 500 {
            if let Some(k) = d.0.pop_front() {
                d.1.remove(&k);
            }
        }
    }
    let relay = |p: Value| {
        tauri::async_runtime::spawn(async move {
            let _ = super::relay_client::notify_alarm(&p).await;
        });
    };
    if flow && truthy(get(&payload, "quiet")) {
        relay(payload);
        return Ok(json!({"delivered": true, "quiet": true}));
    }
    let discord = super::discord_alerts::service().map(|d| {
        let p = payload.clone();
        tauri::async_runtime::spawn(async move { d.notify(&p).await })
    });
    relay(payload.clone());
    let discord_value = || async {
        match discord {
            Some(h) => h.await.unwrap_or(Value::Null),
            None => undef(),
        }
    };
    if !truthy(prefs(&b).get("desktopNotifications")) {
        let d = discord_value().await;
        return Ok(json!({"delivered": truthy(get(&d, "delivered")), "disabled": true, "discord": d}));
    }
    let test = b.test.load(Ordering::SeqCst);
    if !test && !harness(&b) {
        let body = if truthy(get(&payload, "message")) {
            js_string(get(&payload, "message").unwrap())
        } else {
            format!("{symbol} · {}", ko_locale(to_number(get(&payload, "price"))))
        };
        let body = slice16(&body, 1000);
        let (t2, click) = (title.clone(), notify_click(win));
        tauri::async_runtime::spawn_blocking(move || crate::host::toast::show(&t2, &body, true, Some(click)));
    }
    let hidden = !shown(&b, win).0;
    let d = discord_value().await;
    Ok(json!({"delivered": true, "test": test, "hidden": hidden, "discord": d}))
}

// ---------------------------------------------------------------- register

fn ok(v: Value) -> Result<Value, Value> {
    Ok(json!({"ok": true, "data": v}))
}
fn fail(m: String) -> Result<Value, Value> {
    Ok(json!({"ok": false, "error": {"message": m}}))
}
fn wrap(r: Result<Value, String>) -> Result<Value, Value> {
    match r {
        Ok(v) => ok(v),
        Err(e) => fail(e),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let flow = super::flow_history::FlowHistory::open(ctx.user_data.join("flow-history.json"));
    if let Err(e) = &flow {
        crate::host::log(&format!("flow-history: {e}"));
    }
    let b = Arc::new(Bg {
        ctx: ctx.clone(),
        enabled: AtomicBool::new(false),
        test: AtomicBool::new(false),
        quitting: AtomicBool::new(false),
        asking: AtomicBool::new(false),
        tray: Mutex::new(None),
        deliveries: Mutex::new((VecDeque::new(), HashSet::new())),
        flow: Mutex::new(flow),
        modal: Mutex::new(None),
        fake: Mutex::new(None),
    });
    let _ = BG.set(b);
    if ctx.app.is_some() {
        super::app_preferences::on_change(|_p| {
            if let Some(b) = bg() {
                for w in window_ids(&b) {
                    send_visibility(&b, w);
                }
                // the file was just written: read the language again now (the JS cache could keep the old one 1.5 s)
                super::main_locale::reread();
                rebuild_tray(&b);
            }
        });
    }

    r.handle("window:render-visibility", |c| async move {
        let b = bg().unwrap();
        wrap(if known(&b, c.win) { Ok(visibility(&b, c.win)) } else { Err(l("ui.0fa5ab722cd7")) })
    });
    r.handle("app:background-state", |_c| async move { ok(state()) });
    r.handle("app:hide-background", |c| async move {
        let b = bg().unwrap();
        wrap(if known(&b, c.win) { Ok(json!({"hidden": hide_to_background(&b, c.win)})) } else { Err(l("ui.0fa5ab722cd7")) })
    });
    r.handle("app:reopen", |_c| async move {
        open();
        ok(state())
    });
    r.handle("app:quit", |c| async move {
        if c.ctx.app.is_some() {
            tauri::async_runtime::spawn(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                quit();
            });
        }
        ok(json!({"quitting": true}))
    });
    r.handle("flow:history", |c| async move {
        let b = bg().unwrap();
        if !known(&b, c.win) {
            return fail("Unknown window".into());
        }
        let r = b.flow.lock().unwrap().as_ref().map(|f| f.list()).map_err(|e| e.clone());
        wrap(r)
    });
    r.handle("alerts:notify", |c| async move {
        let b = bg().unwrap();
        let p = c.arg(0).clone();
        let p = if truthy(Some(&p)) { p } else { json!({}) };
        wrap(alerts_notify(b, c.win, p).await)
    });
    // `closeAck` (preload) sends it; Electron has no listener and drops it. Same here, without the "no Rust handler" log line.
    r.on("app:close-ack", |_c| async move { Ok(Value::Null) });
    r.on("app:close-choice", |c| async move {
        let v = c.arg(0).as_str().unwrap_or("");
        let v = if ["quit", "background", "cancel"].contains(&v) { v } else { "cancel" };
        finish_modal(c.win, (v.to_string(), c.arg(1) == &Value::Bool(true)));
        Ok(Value::Null)
    });

    // sidecar stand-in (rust-host/hosted/background.cjs) while windows still live in the sidecar
    r.handle("__bg:start", |c| async move {
        let o = c.arg(0);
        start(o.get("enabled") != Some(&Value::Bool(false)), o.get("test") == Some(&Value::Bool(true)));
        Ok(Value::Null)
    });
    r.handle("__bg:close", |c| async move {
        let win = c.arg(0).as_u64().unwrap_or(0);
        tauri::async_runtime::spawn(ask_close(win));
        Ok(Value::Null)
    });
    r.handle("__bg:visibility", |c| async move {
        window_event(c.arg(0).as_u64().unwrap_or(0));
        Ok(Value::Null)
    });
    r.handle("__bg:state", |_c| async move { Ok(state()) });
    r.handle("__bg:open", |_c| async move {
        open();
        Ok(Value::Null)
    });
    r.handle("__bg:quit", |_c| async move {
        quit();
        Ok(Value::Null)
    });

    if ctx.app.is_some() || !test_env() {
        return;
    }
    r.handle("__test:bg", |c| async move {
        let b = bg().unwrap();
        let op = c.arg(0).as_str().unwrap_or("").to_string();
        let a = c.arg(1).clone();
        let mut g = b.fake.lock().unwrap();
        let f = g.get_or_insert_with(Fake::default);
        Ok(match op.as_str() {
            "windows" => {
                f.windows = a.as_array().cloned().unwrap_or_default().iter()
                    .map(|w| (w["id"].as_u64().unwrap_or(0), w["visible"].as_bool().unwrap_or(true), w["minimized"].as_bool().unwrap_or(false)))
                    .collect();
                Value::Null
            }
            "prefs" => {
                f.prefs = Some(a);
                Value::Null
            }
            "start" => {
                drop(g);
                start(a.get("enabled") == Some(&Value::Bool(true)), a.get("test") == Some(&Value::Bool(true)));
                Value::Null
            }
            "keepAlive" => {
                drop(g);
                json!(keep_alive())
            }
            "quitting" => json!(b.quitting.load(Ordering::SeqCst)),
            _ => {
                let mut m = Map::new();
                m.insert("error".into(), json!(format!("unknown op {op}")));
                Value::Object(m)
            }
        })
    });
}
