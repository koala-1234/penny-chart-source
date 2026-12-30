//! Port of `options-popup.cjs`: dialogs / option windows of an app page popped out into real windows by renderer/popout.mjs
//! (`window.open('', 'pennyPopup<n>', 'popup=yes,width=..,height=..,minWidth=..,minHeight=..')`). Only those named pop-ups
//! with an empty / about:blank url are allowed; every other window.open is denied. [`popup_options`] is the JS
//! `setWindowOpenHandler` result (geometry next to the parent, cascade by 28 px, kept inside the work area, options size
//! 740x540 at least), [`register`] adds `window:focus-popup` (send) and the host's new-window hook.
//! Host flow: wins.rs injects a `window.open` wrapper that first sends `__win:popup-intent` [url, name, features]
//! synchronously (Tauri's new-window handler gets only the url); the hook ([`new_window`]) checks that intent, builds the
//! frameless pop-up window in the opener's WebView2 environment (so `window.open` returns the live window the opener writes
//! into), keeps it as an owned window of the opener, fits it to the screen, denies its own pop-ups and navigation, and
//! closes it with the opener. Differences: the pop-up has no shim; a tiny init script gives `-webkit-app-region:drag` and
//! double-click maximize through `penny_win`; its title follows `document.title` (Electron did the same).
use super::win_common as wc;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

fn name_ok(n: &str) -> bool {
    // /^penny(Popup\d+|Options)$/
    match n.strip_prefix("penny") {
        Some("Options") => true,
        Some(rest) => rest.strip_prefix("Popup").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// `Object.fromEntries(String(features||'').split(',').map(s=>s.split('=')).filter(p=>p[0]).map(p=>[p[0].trim(),(p[1]||'').trim()]))`
pub fn parse_features(features: &str) -> Map<String, Value> {
    let mut m = Map::new();
    for part in features.split(',') {
        let mut kv = part.split('=');
        let k = kv.next().unwrap_or("");
        if k.is_empty() {
            continue;
        }
        let v = kv.next().unwrap_or("");
        m.insert(super::ui_common::js_trim(k).to_string(), json!(super::ui_common::js_trim(v)));
    }
    m
}
fn number(m: &Map<String, Value>, k: &str) -> f64 {
    match m.get(k) {
        Some(Value::String(s)) => super::ui_common::str_to_number(s),
        _ => f64::NAN,
    }
}
/// `x||d` for a JS number
fn or(x: f64, d: f64) -> f64 {
    if x.is_nan() || x == 0.0 {
        d
    } else {
        x
    }
}

/// The window-open handler: `{action:'deny'}` or `{action:'allow', overrideBrowserWindowOptions}`. `count` is the opener's
/// counter (incremented for an allowed pop-up), `parent` the opener window (None = destroyed), `b` its bounds or the primary
/// work area, `wa` the work area of the display matching `b`.
#[allow(clippy::too_many_arguments)]
pub fn popup_options(ctx: &Ctx, frame_name: &str, url: &str, features: &str, parent: Option<u64>, b: &Value, wa: &Value, count: &mut u64) -> Value {
    if !name_ok(frame_name) || (!url.is_empty() && url != "about:blank") {
        return json!({"action": "deny"});
    }
    let f = parse_features(features);
    let n = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
    let width = or(number(&f, "width"), 1100.0).min(n(wa, "width") - 40.0);
    let height = or(number(&f, "height"), 820.0).min(n(wa, "height") - 80.0);
    let step = ((*count % 6) * 28) as f64;
    *count += 1;
    let x = n(wa, "x").max((n(b, "x") + 60.0 + step).min(n(wa, "x") + n(wa, "width") - width));
    let y = n(wa, "y").max((n(b, "y") + 60.0 + step).min(n(wa, "y") + n(wa, "height") - height - 40.0));
    let fmw = number(&f, "minWidth");
    let is_options = frame_name == "pennyOptions" || fmw >= 740.0;
    let min_width = n(wa, "width").min(if is_options { 740.0 } else { 460f64.max(or(fmw, 460.0)) });
    let min_height = n(wa, "height").min(if is_options { 540.0 } else { 340f64.max(or(number(&f, "minHeight"), 340.0)) });
    let mut o = wc::obj(vec![
        ("x", json!(x)),
        ("y", json!(y)),
        ("width", json!(width.max(min_width))),
        ("height", json!(height.max(min_height))),
        ("useContentSize", json!(true)),
        ("minWidth", json!(min_width)),
        ("minHeight", json!(min_height)),
        ("title", json!(if is_options { super::main_locale::l("en103.main.optPopup.title") } else { "Penny Chart".into() })),
        ("backgroundColor", json!("#191919")),
        ("autoHideMenuBar", json!(true)),
        ("frame", json!(false)),
        ("show", json!(true)),
    ]);
    if let Some(p) = parent {
        o.insert("parent".into(), json!(p));
    }
    o.insert("modal".into(), json!(false));
    o.insert("icon".into(), json!(super::app_icon::option(ctx)));
    o.insert("webPreferences".into(), json!({"sandbox": true, "contextIsolation": true, "nodeIntegration": false}));
    json!({"action": "allow", "overrideBrowserWindowOptions": o})
}

#[derive(Default)]
struct Opener {
    count: u64,
    intent: Option<(String, String, String)>,
    popups: HashMap<String, u64>,
}
fn openers() -> &'static Mutex<HashMap<u64, Opener>> {
    static O: OnceLock<Mutex<HashMap<u64, Opener>>> = OnceLock::new();
    O.get_or_init(Default::default)
}
fn opener_geometry(ctx: &Ctx, opener: u64) -> (Option<u64>, Value, Value) {
    let parent = wc::alive(ctx, opener).then_some(opener);
    let b = match parent {
        Some(p) => wc::bounds(ctx, p),
        None => wc::primary(ctx)["workArea"].clone(),
    };
    let wa = wc::display_matching(ctx, &b)["workArea"].clone();
    (parent, b, wa)
}

/// Drag / double-click maximize for the pop-up's frameless head, and `__pennyWin(op)` for its window buttons (popout.mjs addCaption).
/// - WebView2 runs the document-created scripts twice, back to back and in the same global, while `window.open('')`
///   creates the pop-up (its initial empty document, then the about:blank commit that keeps the window). Tauri's scripts
///   then threw "Cannot redefine property: ipc / postMessage / metadata / __TAURI_PATTERN__ / path /
///   __TAURI_EVENT_PLUGIN_INTERNALS__" at their first non-configurable `Object.defineProperty` (window.onerror never sees
///   those). This script comes after Tauri's: its first run lets the second pass skip defining a property that is already
///   there and non-configurable (on window, `__TAURI_INTERNALS__` and its `plugins`, so the first pass's values stay), its
///   second run (both come inside the opener's `window.open` call) puts the real `Object.defineProperty` back and adds
///   nothing; a timer does the same if a WebView2 runs them only once.
/// - The opener's `document.open()` erases the window's event listeners: the mousedown listener is added again after it.
const POPUP_JS: &str = "(function(){var W=window;W.__pennyPopupRuns=(W.__pennyPopupRuns||0)+1;var put=function(){if(W.__pennyPopupDP){Object.defineProperty=W.__pennyPopupDP;delete W.__pennyPopupDP;}};if(W.__pennyPopupRuns>1){put();return;}setTimeout(put,0);var DP=Object.defineProperty;DP(W,'__pennyPopupDP',{value:DP,configurable:true,writable:true});Object.defineProperty=function(o,k,d){var I=W.__TAURI_INTERNALS__;if(o!=null&&(o===W||o===I||(I&&o===I.plugins))){var c=Object.getOwnPropertyDescriptor(o,k);if(c&&!c.configurable)return o;}return DP.apply(this,arguments);};var ok=function(){return window.__TAURI_INTERNALS__&&typeof window.__TAURI_INTERNALS__.invoke==='function';};var me=function(){try{return window.__TAURI_INTERNALS__.metadata.currentWindow.label;}catch(e){return null;}};var op=W.__pennyWin=function(o){return ok()?window.__TAURI_INTERNALS__.invoke('penny_win',{op:o,popup:me()}).catch(function(){}):undefined;};W.resizeTo=function(w,h){if(ok())window.__TAURI_INTERNALS__.invoke('penny_win',{op:'resizeTo',width:+w,height:+h,popup:me()}).catch(function(){});};var R=/^(A|BUTTON|INPUT|SELECT|TEXTAREA|LABEL|SUMMARY|OPTION|VIDEO|AUDIO|IFRAME|CANVAS)$/;var down=function(e){if(e.button!==0||e.defaultPrevented)return;for(var el=e.target instanceof Element?e.target:e.target&&e.target.parentElement;el&&el.nodeType===1;el=el.parentElement){if(R.test(el.tagName)||el.isContentEditable||el.getAttribute('role')==='button')return;var cs=getComputedStyle(el),r=String(cs.getPropertyValue('-webkit-app-region')||cs.appRegion||'').trim();if(r==='no-drag')return;if(r==='drag'){if(e.detail===2)op('toggleMaximize');else if(e.detail<=1)op('startDrag');return;}}};var add=function(){W.addEventListener('mousedown',down,true);};add();var DO=Document.prototype.open;Document.prototype.open=function(){var r=DO.apply(this,arguments);if(this===W.document)add();return r;};})();";

/// The host's new-window hook (wins::set_new_window_hook): opener `win` called `window.open(url)`.
pub fn new_window(app: &tauri::AppHandle, opener: u64, url: &url::Url, features: tauri::webview::NewWindowFeatures) -> tauri::webview::NewWindowResponse<tauri::Wry> {
    use tauri::webview::NewWindowResponse;
    let Some(h) = crate::host::host(app) else { return NewWindowResponse::Deny };
    let ctx = h.ctx.clone();
    let Some((iu, name, feats)) = openers().lock().unwrap().entry(opener).or_default().intent.take() else { return NewWindowResponse::Deny };
    // the wrapper saw '' (Tauri gives about:blank for it)
    let u = if url.as_str() == "about:blank" && (iu.is_empty() || iu == "about:blank") { iu.clone() } else { url.to_string() };
    let (parent, b, wa) = opener_geometry(&ctx, opener);
    let r = {
        let mut g = openers().lock().unwrap();
        let o = g.entry(opener).or_default();
        popup_options(&ctx, &name, &u, &feats, parent, &b, &wa, &mut o.count)
    };
    let Some(o) = r.get("overrideBrowserWindowOptions").cloned() else { return NewWindowResponse::Deny };
    let id = wc::alloc_id();
    let n = |k: &str| o.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
    let first = std::sync::atomic::AtomicBool::new(true);
    let mut bld = tauri::WebviewWindowBuilder::new(app, crate::wins::label(id), tauri::WebviewUrl::External("about:blank".parse().unwrap()))
        .window_features(features)
        .disable_drag_drop_handler()
        .title(o.get("title").and_then(|v| v.as_str()).unwrap_or("Penny Chart"))
        .position(n("x"), n("y"))
        .inner_size(n("width"), n("height"))
        .min_inner_size(n("minWidth"), n("minHeight"))
        .decorations(false)
        .visible(true)
        .background_color(tauri::window::Color(0x19, 0x19, 0x19, 255))
        .initialization_script(POPUP_JS)
        .on_navigation(move |_u| first.swap(false, std::sync::atomic::Ordering::SeqCst))
        .on_new_window(|_u, _f| NewWindowResponse::Deny)
        .on_document_title_changed(|w, t| {
            let _ = w.set_title(&t);
        });
    if let Ok(img) = tauri::image::Image::from_path(super::app_icon::file(&ctx)) {
        bld = match bld.icon(img) {
            Ok(b2) => b2,
            Err(_) => return NewWindowResponse::Deny,
        };
    }
    use tauri::Manager as _;
    if let Some(pw) = parent.and_then(|p| app.get_webview_window(&crate::wins::label(p))) {
        bld = match bld.parent(&pw) {
            Ok(b2) => b2,
            Err(_) => return NewWindowResponse::Deny,
        };
    }
    let window = match bld.build() {
        Ok(w) => w,
        Err(e) => {
            crate::host::log(&format!("popup create failed: {e}"));
            return NewWindowResponse::Deny;
        }
    };
    // 4.0.16: the pop-up can be minimized, so it needs its own taskbar button (an owned window has none by default)
    crate::wins::taskbar_button(&window);
    note_child(&ctx, opener, &name, id, &o);
    {
        let w2 = window.clone();
        window.on_window_event(move |ev| {
            if let tauri::WindowEvent::Destroyed = ev {
                let id = crate::wins::win_id(w2.label());
                for o in openers().lock().unwrap().values_mut() {
                    o.popups.retain(|_, v| *v != id);
                }
                wc::dispatch(id, "closed", &Value::Null);
            }
        });
    }
    // `window.close()` on the pop-up (popout.mjs closes it from the opener: `win.close()`): wry destroys only its webview
    // container, so the frameless window is destroyed with the page (wins::close_with_page, as for every app window)
    crate::wins::close_with_page(&window);
    NewWindowResponse::Create { window }
}

/// `did-create-window`: remember the child by name, fit it, close it with its owner.
fn note_child(ctx: &Arc<Ctx>, opener: u64, name: &str, child: u64, options: &Value) {
    openers().lock().unwrap().entry(opener).or_default().popups.insert(name.to_string(), child);
    wc::adopt(child, options);
    super::fit_window::attach(ctx, child);
    let ctx2 = ctx.clone();
    let lid = wc::once(opener, "closed", move |_| {
        if let Some(w) = {
            use tauri::Manager as _;
            ctx2.app.as_ref().and_then(|a| a.get_webview_window(&crate::wins::label(child)))
        } {
            let _ = w.close();
        }
    });
    wc::once(child, "closed", move |_| wc::off(opener, lid));
}

/// `child` is an open pop-up of the window `opener`.
pub fn is_popup_of(opener: u64, child: u64) -> bool {
    child != 0 && (child == opener || openers().lock().unwrap().get(&opener).is_some_and(|o| o.popups.values().any(|v| *v == child)))
}

/// `window:focus-popup` [name] from the opener.
pub fn focus_popup(ctx: &Ctx, opener: u64, name: &Value) {
    let Some(name) = name.as_str().filter(|n| name_ok(n)) else { return };
    let Some(child) = openers().lock().unwrap().get(&opener).and_then(|o| o.popups.get(name).copied()) else { return };
    if !wc::alive(ctx, child) {
        return;
    }
    use tauri::Manager as _;
    if let Some(w) = ctx.app.as_ref().and_then(|a| a.get_webview_window(&crate::wins::label(child))) {
        if w.is_minimized().unwrap_or(false) {
            let _ = w.unminimize();
        }
        let _ = w.show();
        let _ = w.set_focus();
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() {
        crate::wins::set_new_window_hook(Arc::new(new_window));
    }
    r.on("window:focus-popup", |c| async move {
        focus_popup(&c.ctx, c.win, &wc::arg(&c, 0).unwrap_or(Value::Null));
        Ok(Value::Null)
    });
    // the page's window.open wrapper (wins.rs), synchronous: [url, name, features]
    r.on_sync("__win:popup-intent", |c| {
        let g = |i| wc::arg(&c, i).map(|v| crate::jsutil::js_string(&v)).unwrap_or_default();
        openers().lock().unwrap().entry(c.win).or_default().intent = Some((g(0), g(1), g(2)));
        Ok(crate::ipc::undef())
    });
    if !wc::test_mode(ctx) {
        return;
    }
    // [opener, frameName, url, features] -> the handler's answer (the opener's counter is kept)
    r.handle("__test:win:popup", |c| async move {
        let opener = wc::arg(&c, 0).and_then(|v| v.as_u64()).unwrap_or(0);
        let g = |i| wc::arg(&c, i).map(|v| crate::jsutil::js_string(&v)).unwrap_or_default();
        let (parent, b, wa) = opener_geometry(&c.ctx, opener);
        let mut gl = openers().lock().unwrap();
        let o = gl.entry(opener).or_default();
        Ok(crate::ipc::wrap(popup_options(&c.ctx, &g(1), &g(2), &g(3), parent, &b, &wa, &mut o.count)))
    });
}
