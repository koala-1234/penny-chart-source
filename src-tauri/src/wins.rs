// Windows: creation from Electron BrowserWindow options, window events -> `winev`, and the `win.*` call ops.
use crate::host::{log, Host, WinInfo};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::webview::PageLoadEvent;
use tauri::window::Color;
use tauri::{
    Emitter, EventTarget, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

/// Base URL of the app's own asset server on Windows (`use_https_scheme` false).
pub const APP_BASE: &str = "http://tauri.localhost/";
/// Host endpoints a page must be able to reach: sendSync (pennysync) and Tauri IPC.
const HOST_CONNECT: &str = "http://pennysync.localhost http://ipc.localhost ipc:";

/// Adds HOST_CONNECT to connect-src of every CSP <meta> tag (or derives connect-src from default-src).
pub fn patch_csp_meta(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + 128);
    let mut last = 0;
    let mut changed = false;
    let mut from = 0;
    while let Some(i) = lower[from..].find("content-security-policy").map(|i| i + from) {
        from = i + 1;
        let tag_start = lower[..i].rfind('<')?;
        let tag_end = i + lower[i..].find('>')?;
        let tag = &lower[tag_start..tag_end];
        if !tag.starts_with("<meta") {
            continue;
        }
        let Some(c) = tag.find("content=") else { continue };
        let q_pos = tag_start + c + 8;
        let q = html.as_bytes()[q_pos] as char;
        if q != '"' && q != '\'' {
            continue;
        }
        let v_start = q_pos + 1;
        let Some(v_len) = html[v_start..tag_end].find(q) else { continue };
        let policy = &html[v_start..v_start + v_len];
        let new_policy = patch_policy(policy);
        if new_policy != policy {
            out.push_str(&html[last..v_start]);
            out.push_str(&new_policy);
            last = v_start + v_len;
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    out.push_str(&html[last..]);
    Some(out)
}

fn patch_policy(policy: &str) -> String {
    let dirs: Vec<String> = policy.split(';').map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect();
    let name = |d: &str| d.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    let srcs = |d: &str| d.split_whitespace().skip(1).filter(|s| *s != "'none'").collect::<Vec<_>>().join(" ");
    let mut out = dirs.clone();
    let mut changed = false;
    if let Some(i) = dirs.iter().position(|d| name(d) == "connect-src") {
        out[i] = format!("connect-src {} {HOST_CONNECT}", srcs(&dirs[i])).replace("  ", " ");
        changed = true;
    } else if let Some(d) = dirs.iter().find(|d| name(d) == "default-src") {
        out.push(format!("connect-src {} {HOST_CONNECT}", srcs(d)).replace("  ", " "));
        changed = true;
    }
    // stage 10 (modules): a page that may frame `penny-module:` also gets the origin WebView2 really serves it from
    if let Some(i) = out.iter().position(|d| name(d) == "frame-src") {
        let has_scheme = out[i].split_whitespace().skip(1).any(|s| s.eq_ignore_ascii_case("penny-module:"));
        if has_scheme && !out[i].split_whitespace().any(|s| s == PENNY_MODULE_ORIGIN) {
            out[i] = format!("{} {PENNY_MODULE_ORIGIN} {PENNY_ADDON_ORIGINS}", out[i]);
            changed = true;
        }
    }
    if !changed {
        return policy.to_string();
    }
    out.join("; ")
}

/// Where WebView2 serves the `penny-module://` scheme (wry maps a custom scheme to `http://<scheme>.localhost`).
pub const PENNY_MODULE_ORIGIN: &str = "http://penny-module.localhost";
/// Add-on panels: `http://penny-addon.<add-on id>.localhost` (a CSP wildcard can only stand at the left end).
pub const PENNY_ADDON_ORIGINS: &str = "http://*.localhost";

// ---------------------------------------------------------------- stage 10: windows the host owns
// Windows created by Rust modules (mods/win_common.rs) instead of the sidecar. Their events go to the listeners below
// (the sidecar does not know them); closing one runs the close guards, then `close` listeners, then destroys it.

/// `(window id, event, data)`, for every window (host-owned or not). Events: `close` (host-owned, before it closes),
/// `closed`, `focus`, `blur`, `move`, `resize`, `minimize`, `restore`, `maximize`, `unmaximize`, `show`, `hide`,
/// `did-start-loading`, `dom-ready`, `did-finish-load`, `ready-to-show`, `display-metrics-changed`.
pub type WinListener = Arc<dyn Fn(u64, &str, &Value) + Send + Sync>;
/// Returns true to keep the window open (Electron `event.preventDefault()` in `'close'`).
pub type CloseGuard = Arc<dyn Fn(u64) -> bool + Send + Sync>;
/// `window.open` in an app window that allows pop-ups: (app, opener window id, url, features) -> what to do.
pub type NewWindowHook = Arc<
    dyn Fn(&tauri::AppHandle, u64, &url::Url, tauri::webview::NewWindowFeatures) -> tauri::webview::NewWindowResponse<tauri::Wry> + Send + Sync,
>;

static LISTENERS: Mutex<Vec<WinListener>> = Mutex::new(Vec::new());
static CLOSE_GUARDS: Mutex<Vec<CloseGuard>> = Mutex::new(Vec::new());
static OWNED: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
static NEW_WINDOW: OnceLock<NewWindowHook> = OnceLock::new();

pub fn add_listener(f: WinListener) {
    LISTENERS.lock().unwrap().push(f);
}
pub fn add_close_guard(f: CloseGuard) {
    CLOSE_GUARDS.lock().unwrap().push(f);
}
pub fn set_new_window_hook(f: NewWindowHook) {
    let _ = NEW_WINDOW.set(f);
}
pub fn is_host_owned(win: u64) -> bool {
    OWNED.lock().unwrap().as_ref().is_some_and(|s| s.contains(&win))
}
fn set_owned(win: u64, on: bool) {
    let mut g = OWNED.lock().unwrap();
    let s = g.get_or_insert_with(HashSet::new);
    if on {
        s.insert(win);
    } else {
        s.remove(&win);
    }
}
/// Calls every listener (outside the lock).
pub fn notify(win: u64, ev: &str, data: &Value) {
    let ls: Vec<WinListener> = LISTENERS.lock().unwrap().clone();
    for f in ls {
        f(win, ev, data);
    }
}
/// A window event: the listeners always, the sidecar only for the windows it created.
fn winev_all(h: &Host, win: u64, ev: &str, data: Option<Value>) {
    notify(win, ev, data.as_ref().unwrap_or(&Value::Null));
    if !is_host_owned(win) {
        h.winev(win, ev, data);
    }
}
/// Electron `win.close()` / the user's X. Host-owned window: close guards (may keep it), `close` listeners, destroy.
/// Sidecar window: the sidecar's `close-requested`, as before. main.rs `penny_win("close")` should call this.
pub fn request_close(h: &Host, win: u64) {
    if !is_host_owned(win) {
        h.winev(win, "close-requested", None);
        return;
    }
    let guards: Vec<CloseGuard> = CLOSE_GUARDS.lock().unwrap().clone();
    if guards.iter().any(|g| g(win)) {
        return;
    }
    notify(win, "close", &Value::Null);
    if let Some(w) = h.app.get_webview_window(&label(win)) {
        let _ = w.destroy();
    }
}

/// Navigation rule of an app window (`will-navigate` / `will-redirect` handlers of the JS modules: only `file://`, i.e.
/// the app's own pages).
pub fn app_url_allowed(u: &url::Url) -> bool {
    let s = u.as_str();
    s.starts_with(APP_BASE) || s.starts_with("https://tauri.localhost/") || s.starts_with("tauri://localhost/")
}

/// Injected after the shim: `window.open(url, name, features)` first tells the host the frame name and features
/// (Tauri's new-window handler gets only the url) through the synchronous channel `__win:popup-intent` (mods/options_popup.rs).
const POPUP_INTENT_JS: &str = "(function(){var o=window.open;if(typeof o!=='function'||window.__pennyOpenWrapped)return;window.__pennyOpenWrapped=true;window.open=function(u,n,f){try{var x=new XMLHttpRequest();x.open('POST','http://pennysync.localhost/'+encodeURIComponent('__win:popup-intent'),false);x.setRequestHeader('X-Penny-Win',String((window.__PENNY__||{}).win||0));x.send(JSON.stringify([u==null?'':String(u),n==null?'':String(n),f==null?'':String(f)]));}catch(e){}return o.apply(this,arguments);};})();\n";

pub type R<T = Value> = Result<T, Value>;

pub fn err(msg: impl Into<String>) -> Value {
    json!({"message": msg.into()})
}

pub fn label(win: u64) -> String {
    format!("w{win}")
}

pub fn win_id(label: &str) -> u64 {
    label.strip_prefix('w').and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn num(a: &Value, k: &str) -> Option<f64> {
    a.get(k).and_then(|v| v.as_f64())
}

fn boolean(a: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|k| a.get(*k).and_then(|v| v.as_bool()))
}

pub fn get_win(h: &Host, a: &Value) -> R<WebviewWindow> {
    let id = a.get("win").and_then(|v| v.as_u64()).ok_or_else(|| err("missing win"))?;
    h.app.get_webview_window(&label(id)).ok_or_else(|| json!({"message": format!("no window {id}"), "code":"ENOWIN"}))
}

/// `#rgb`, `#rrggbb`, `#aarrggbb` (Electron's ARGB order), `#rrggbbaa` is not Electron syntax.
pub fn parse_color(s: &str) -> Option<Color> {
    let h = s.trim().strip_prefix('#')?;
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    match h.len() {
        3 => {
            let c: Vec<u8> = h.chars().filter_map(|c| c.to_digit(16).map(|d| (d * 17) as u8)).collect();
            (c.len() == 3).then(|| Color(c[0], c[1], c[2], 255))
        }
        6 => Some(Color(p(0)?, p(2)?, p(4)?, 255)),
        8 => Some(Color(p(2)?, p(4)?, p(6)?, p(0)?)),
        _ => None,
    }
}

/// What a window loads: an app page (renderer/x -> app URL x) or an external URL.
pub enum Target {
    App(String),
    External(url::Url),
}

impl Target {
    pub fn has_bridge(&self) -> bool {
        match self {
            Target::App(_) => true,
            Target::External(u) => u.scheme() == "data",
        }
    }
    pub fn full_url(&self) -> R<url::Url> {
        match self {
            Target::App(p) => url::Url::parse(APP_BASE).unwrap().join(p).map_err(|e| err(e.to_string())),
            Target::External(u) => Ok(u.clone()),
        }
    }
    fn webview_url(&self) -> WebviewUrl {
        match self {
            // Tauri maps exactly "index.html" to "/", keep the file name in the URL like Electron's file URL
            Target::App(p) if p == "index.html" => WebviewUrl::App(PathBuf::from("./index.html")),
            Target::App(p) => WebviewUrl::App(PathBuf::from(p)),
            Target::External(u) => WebviewUrl::External(u.clone()),
        }
    }
}

pub fn resolve_target(h: &Host, a: &Value) -> R<Option<Target>> {
    if let Some(u) = a.get("url").and_then(|v| v.as_str()) {
        let parsed = url::Url::parse(u).map_err(|e| err(format!("bad url: {e}")))?;
        if parsed.scheme() == "file" {
            // file:// URL into ROOT/renderer -> treat like `file`
            if let Ok(p) = parsed.to_file_path() {
                let mut rel = p.to_string_lossy().to_string();
                if let Some(q) = parsed.query() {
                    rel = format!("{rel}?{q}");
                }
                if let Some(f) = parsed.fragment() {
                    rel = format!("{rel}#{f}");
                }
                return Ok(Some(Target::App(map_file(h, &rel)?)));
            }
        }
        return Ok(Some(Target::External(parsed)));
    }
    if let Some(f) = a.get("file").and_then(|v| v.as_str()) {
        return Ok(Some(Target::App(map_file(h, f)?)));
    }
    Ok(None)
}

/// `renderer/x.html?q#h` (relative to ROOT; absolute paths inside ROOT accepted) -> `x.html?q#h`.
fn map_file(h: &Host, f: &str) -> R<String> {
    let split = f.find(['?', '#']).unwrap_or(f.len());
    let (path, rest) = f.split_at(split);
    let mut p = path.replace('\\', "/");
    let root = h.root.to_string_lossy().replace('\\', "/");
    let root = root.trim_end_matches('/');
    if p.len() > root.len() && p[..root.len()].eq_ignore_ascii_case(root) && p.as_bytes()[root.len()] == b'/' {
        p = p[root.len() + 1..].to_string();
    }
    let p = p.trim_start_matches("./");
    let inner = p
        .strip_prefix("renderer/")
        .ok_or_else(|| err(format!("only files under renderer/ can be loaded in stage 0: {f}")))?;
    Ok(format!("{inner}{rest}"))
}

fn read(p: &Path) -> Option<String> {
    match std::fs::read_to_string(p) {
        Ok(s) => Some(s),
        Err(e) => {
            log(&format!("cannot read {}: {e}", p.display()));
            None
        }
    }
}

/// Module and script-runner frames talk to the app only through `parent.postMessage` (module-host.mjs asks for the
/// permissions there). Tauri's own call function is put into them as well (see TOP below); WebView2 does not hand a frame's
/// messages to the app and the page CSP stops the fetch, but the way out is closed here too, before any page script runs.
const MODULE_FRAME_JS: &str = r#"if(window.top!==window.self&&(location.hostname==='penny-module.localhost'||location.hostname.startsWith('penny-addon.'))){(()=>{
 const no=()=>{throw Error('not available in a module')};
 for(const [o,k] of [[window.chrome&&window.chrome.webview,'postMessage'],[window.chrome&&window.chrome.webview,'postMessageWithAdditionalObjects'],[window.chrome,'webview'],[window,'ipc'],[window,'__TAURI_INTERNALS__']]){
  if(!o)continue;const v=k==='postMessage'||k==='postMessageWithAdditionalObjects'?no:undefined;
  try{Object.defineProperty(o,k,{value:v,writable:false,configurable:false});}catch{}
 }
})();}
"#;

/// `window.__PENNY__ = {...};` + codec.cjs + shim.js + preload wrapper, read from disk now.
pub fn init_script(h: &Host, win: u64, preload: Option<&str>, overlay: &Value) -> String {
    let rh = h.root.join("rust-host");
    let shim_path = std::env::var("PENNY_SHIM").ok().filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| rh.join("shim.js"));
    let mut s = format!(
        "window.__PENNY__ = {};\n",
        json!({"win": win, "preloadName": preload, "overlay": overlay, "oldStorage": h.ctx.user_data.join(crate::profile_import::PAGE_STORAGE).is_file()})
    );
    // WebView2 runs document-created scripts in every frame (wry ignores Tauri's main-frame-only flag on Windows).
    // Electron puts the preload in the top frame only, so the bridge (codec, shim, preload) is kept out of child frames:
    // in the sandboxed script-runner / module iframes (origin "null") the shim's event listen made Tauri IPC answer
    // 500 "Origin header is not a valid URL", and its sync XHR / inline styles broke their CSP.
    const TOP: &str = "if(window.top===window.self){\n";
    s.push_str(MODULE_FRAME_JS);
    s.push_str(TOP);
    if let Some(c) = read(&rh.join("codec.cjs")) {
        s.push_str(&c);
        s.push_str("\n;\n");
    }
    let shim = read(&shim_path);
    if let Some(c) = &shim {
        s.push_str(c);
        s.push_str("\n;\n");
    }
    s.push_str("}\n");
    if shim.is_some() {
        s.push_str(POPUP_INTENT_JS);
    }
    if let (Some(p), true) = (preload, shim.is_some()) {
        let pp = if Path::new(p).is_absolute() { PathBuf::from(p) } else { h.root.join(p) };
        if let Some(src) = read(&pp) {
            s.push_str(TOP);
            s.push_str("window.__pennyRunPreload(function(require, process, module, exports){\n");
            s.push_str(&src);
            s.push_str("\n});\n}\n");
        }
    }
    s
}

pub fn bounds_of(w: &WebviewWindow) -> Value {
    let sf = w.scale_factor().unwrap_or(1.0);
    let pos = w.outer_position().map(|p| p.to_logical::<f64>(sf)).unwrap_or(LogicalPosition::new(0.0, 0.0));
    let size = w.outer_size().map(|s| s.to_logical::<f64>(sf)).unwrap_or(LogicalSize::new(0.0, 0.0));
    json!({"x": pos.x.round(), "y": pos.y.round(), "width": size.width.round(), "height": size.height.round()})
}

/// Sets outer bounds in logical px (tao's set_size is the inner size, so add the frame).
pub fn set_bounds(w: &WebviewWindow, x: Option<f64>, y: Option<f64>, width: Option<f64>, height: Option<f64>) -> R<()> {
    let sf = w.scale_factor().unwrap_or(1.0);
    if let (Some(x), Some(y)) = (x, y) {
        w.set_position(LogicalPosition::new(x, y)).map_err(|e| err(e.to_string()))?;
    }
    if width.is_some() || height.is_some() {
        let outer = w.outer_size().map(|s| s.to_logical::<f64>(sf)).unwrap_or(LogicalSize::new(800.0, 600.0));
        let inner = w.inner_size().map(|s| s.to_logical::<f64>(sf)).unwrap_or(outer);
        let (fw, fh) = ((outer.width - inner.width).max(0.0), (outer.height - inner.height).max(0.0));
        let nw = width.unwrap_or(outer.width) - fw;
        let nh = height.unwrap_or(outer.height) - fh;
        w.set_size(LogicalSize::new(nw.max(1.0), nh.max(1.0))).map_err(|e| err(e.to_string()))?;
    }
    Ok(())
}

pub async fn create(h: &Arc<Host>, a: Value) -> R {
    let win = a.get("win").and_then(|v| v.as_u64()).ok_or_else(|| err("missing win"))?;
    let lbl = label(win);
    if h.app.get_webview_window(&lbl).is_some() {
        return Err(err(format!("window {win} exists")));
    }
    let o = a.get("options").cloned().unwrap_or_else(|| json!({}));
    let target = resolve_target(h, &a)?.unwrap_or(Target::App("blank.html".into()));
    let preload = a.get("preload").and_then(|v| v.as_str()).map(String::from);
    let overlay = o.get("titleBarOverlay").cloned().unwrap_or(Value::Null);
    let overlay = if overlay == Value::Bool(false) { Value::Null } else { overlay };
    let tbs = o.get("titleBarStyle").and_then(|v| v.as_str()).unwrap_or("default");
    let frameless = o.get("frame") == Some(&Value::Bool(false)) || tbs.starts_with("hidden") || tbs == "customButtonsOnHover" || !overlay.is_null();

    let mut b = WebviewWindowBuilder::new(&h.app, &lbl, target.webview_url())
        .title(o.get("title").and_then(|v| v.as_str()).unwrap_or("Penny Chart"))
        .disable_drag_drop_handler() // Tauri's handler swallows HTML5 drag and drop (rows, tabs, files); paths: page_ui.rs
        .decorations(!frameless)
        .visible(o.get("show").and_then(|v| v.as_bool()).unwrap_or(true))
        .resizable(boolean(&o, &["resizable"]).unwrap_or(true))
        .minimizable(boolean(&o, &["minimizable"]).unwrap_or(true))
        .maximizable(boolean(&o, &["maximizable"]).unwrap_or(true))
        .closable(boolean(&o, &["closable"]).unwrap_or(true))
        .always_on_top(boolean(&o, &["alwaysOnTop"]).unwrap_or(false))
        .skip_taskbar(boolean(&o, &["skipTaskbar"]).unwrap_or(false))
        .fullscreen(boolean(&o, &["fullscreen"]).unwrap_or(false))
        .inner_size(num(&o, "width").unwrap_or(800.0), num(&o, "height").unwrap_or(600.0));
    if let Ok(ud) = std::env::var("PENNY_USER_DATA") {
        if !ud.is_empty() {
            b = b.data_directory(PathBuf::from(ud).join("WebView2"));
        }
    }
    if boolean(&o, &["transparent"]).unwrap_or(false) {
        b = b.transparent(true);
    }
    // 4.0.12 (user): Electron's `hasShadow: false`. A frameless window keeps the system shadow by default, and on Windows 11 that
    // shadow comes with a 1px border round the whole window: the transparent close dialog showed a stray frame around its card.
    if o.get("hasShadow") == Some(&Value::Bool(false)) {
        b = b.shadow(false);
    }
    if boolean(&o, &["focusable"]) == Some(false) {
        b = b.focusable(false).focused(false);
    }
    match (num(&o, "x"), num(&o, "y")) {
        (Some(x), Some(y)) if o.get("center") != Some(&Value::Bool(true)) => b = b.position(x, y),
        _ => b = b.center(), // Electron default: centered
    }
    if num(&o, "minWidth").is_some() || num(&o, "minHeight").is_some() {
        b = b.min_inner_size(num(&o, "minWidth").unwrap_or(0.0), num(&o, "minHeight").unwrap_or(0.0));
    }
    if num(&o, "maxWidth").is_some() || num(&o, "maxHeight").is_some() {
        b = b.max_inner_size(num(&o, "maxWidth").unwrap_or(100_000.0), num(&o, "maxHeight").unwrap_or(100_000.0));
    }
    if let Some(c) = o.get("backgroundColor").and_then(|v| v.as_str()).and_then(parse_color) {
        b = b.background_color(c);
    }
    if let Some(icon) = o.get("icon").and_then(|v| v.as_str()) {
        let p = if Path::new(icon).is_absolute() { PathBuf::from(icon) } else { h.root.join(icon) };
        if let Ok(img) = tauri::image::Image::from_path(&p) {
            b = b.icon(img).map_err(|e| err(e.to_string()))?;
        }
    } else if let Ok(img) = tauri::image::Image::from_path(h.root.join("assets").join("app.ico")) {
        b = b.icon(img).map_err(|e| err(e.to_string()))?;
    }
    if let Some(pid) = o.get("parent").and_then(|v| v.as_u64()) {
        if let Some(p) = h.app.get_webview_window(&label(pid)) {
            b = b.parent(&p).map_err(|e| err(e.to_string()))?;
        }
    }
    // `modal` has no Tauri equivalent; the parent link (owner window) is kept, the parent is not disabled.
    // stage 10: `owner:"host"` = created by a Rust module (events stay in the host); `guard`: "app" (only app pages, the
    // will-navigate/will-redirect rule of every app window with a preload), "deny" (only the first load, splash / pop-ups),
    // "none"; `popups`: window.open goes to the new-window hook (options-popup), otherwise it is denied.
    let owned = a.get("owner").and_then(|v| v.as_str()) == Some("host");
    let is_app = matches!(target, Target::App(_));
    let guard = a.get("guard").and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| {
        if is_app && preload.is_some() { "app".into() } else { "none".into() }
    });
    match guard.as_str() {
        "app" => b = b.on_navigation(app_url_allowed),
        "deny" => {
            let first = AtomicBool::new(true);
            b = b.on_navigation(move |_u| first.swap(false, Ordering::SeqCst));
        }
        _ => {}
    }
    if is_app {
        let popups = a.get("popups").and_then(|v| v.as_bool()).unwrap_or(!owned && preload.as_deref() == Some("preload.cjs"));
        let app2 = h.app.clone();
        // the title follows the page (Electron), except in the windows that keep their own (`page-title-updated` prevented)
        b = b.on_document_title_changed(|w, t| {
            const FOLLOW: &[&str] = &["screener.html", "trading-agents.html", "backtest-lab.html", "help-chat.html", "compass-window.html"];
            if !t.is_empty() && w.url().is_ok_and(|u| FOLLOW.contains(&u.path().rsplit('/').next().unwrap_or(""))) {
                let _ = w.set_title(&t);
            }
        });
        b = b.on_new_window(move |u, features| match (popups, NEW_WINDOW.get()) {
            (true, Some(f)) => f(&app2, win, &u, features),
            _ => tauri::webview::NewWindowResponse::Deny,
        });
    }
    if owned {
        set_owned(win, true);
    }
    if target.has_bridge() {
        b = b.initialization_script(init_script(h, win, preload.as_deref(), &overlay));
    }
    // Pages carry a <meta> CSP whose connect-src would block the host's own endpoints (Electron IPC is CSP-exempt).
    // Served app HTML gets only those endpoints added to connect-src; nothing else in the policy changes.
    b = b.on_web_resource_request(|_req, resp| {
        if crate::ipc::trace_on() {
            log(&format!("[ipctrace] asset {} at={:.2}", _req.uri().path(), crate::ipc::epoch_ms()));
        }
        let html = resp.headers().get("Content-Type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/html"));
        if html {
            if let Some(patched) = std::str::from_utf8(resp.body()).ok().and_then(patch_csp_meta) {
                *resp.body_mut() = std::borrow::Cow::Owned(patched.into_bytes());
            }
        }
    });
    let hp = h.clone();
    b = b.on_page_load(move |w, p| {
        let id = win_id(w.label());
        if std::env::var_os("PENNY_WIN_TRACE").is_some() {
            log(&format!("[trace] w{id} page {:?} {} at {} ms", p.event(), p.url(), crate::host::uptime_ms()));
        }
        if p.event() != PageLoadEvent::Finished {
            if let Some(i) = hp.wins.lock().unwrap().get_mut(w.label()) {
                i.loading = true;
            }
            notify(id, "did-start-loading", &json!({"url": p.url().to_string()}));
            return;
        }
        let first = {
            let mut g = hp.wins.lock().unwrap();
            let e = g.entry(w.label().to_string()).or_default();
            let first = !e.loaded_once;
            e.loaded_once = true;
            e.loading = false;
            first
        };
        // WebView2 gives no separate DOMContentLoaded signal to the host: dom-ready is sent just before did-finish-load.
        winev_all(&hp, id, "dom-ready", None);
        winev_all(&hp, id, "did-finish-load", Some(json!({"url": p.url().to_string()})));
        crate::mods::background::window_event(id);
        if first {
            winev_all(&hp, id, "ready-to-show", None);
        }
        // dev probe: PENNY_HOST_PROBE=<js expression> is evaluated (through win.eval's path) in every loaded
        // renderer/index.html; the result and the time since host start are logged.
        if let Ok(code) = std::env::var("PENNY_HOST_PROBE") {
            let url = p.url().to_string();
            if url.contains("/index.html") || url.ends_with("localhost/") {
                let h2 = hp.clone();
                log(&format!("[probe] w{id} loaded {url} at {} ms", crate::host::uptime_ms()));
                tauri::async_runtime::spawn(async move {
                    let r = eval(&h2, &json!({"win": id, "code": code})).await;
                    log(&format!("[probe] w{id} -> {r:?} at {} ms", crate::host::uptime_ms()));
                });
            }
        }
    });

    h.wins.lock().unwrap().insert(lbl.clone(), WinInfo::default());
    // one window build at a time: two WebView2 creations started together from runtime threads (native boot: splash +
    // hidden main window) could leave the second one without its first page load
    static BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let built = {
        let _g = BUILD.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var_os("PENNY_WIN_TRACE").is_some() {
            log(&format!("[trace] w{win} build start at {} ms", crate::host::uptime_ms()));
        }
        b.build()
    };
    if std::env::var_os("PENNY_WIN_TRACE").is_some() {
        log(&format!("[trace] w{win} build {} at {} ms", if built.is_ok() { "ok" } else { "failed" }, crate::host::uptime_ms()));
    }
    let w = match built {
        Ok(w) => w,
        Err(e) => {
            h.wins.lock().unwrap().remove(&lbl);
            set_owned(win, false);
            return Err(err(format!("window create failed: {e}")));
        }
    };
    {
        // read the window state BEFORE taking `h.wins`: these calls wait for the main thread, and the main thread's
        // page-load handler locks `h.wins` (holding the lock here deadlocked the native boot: splash + main window)
        let (maximized, fullscreen) = (w.is_maximized().unwrap_or(false), w.is_fullscreen().unwrap_or(false));
        let mut g = h.wins.lock().unwrap();
        if let Some(i) = g.get_mut(&lbl) {
            i.maximized = maximized;
            i.fullscreen = fullscreen;
        }
    }
    if !frameless {
        let _ = set_bounds(&w, None, None, num(&o, "width"), num(&o, "height")); // Electron's width / height include the frame
    }
    let he = h.clone();
    let w2 = w.clone();
    w.on_window_event(move |ev| on_event(&he, &w2, ev));
    close_with_page(&w);
    Ok(json!(null))
}

/// `window.close()` in the page raises WebView2's WindowCloseRequested; wry answers it by destroying only its webview
/// container, which left the OS window behind, empty. Electron closes the BrowserWindow (the closed webContents closes its
/// window at once: `closed`, no `close` event). The page is gone by then, so the window is destroyed, not asked to close
/// (a close guard or "keep running in the background" would keep an empty window). After the callback, through the event
/// loop. Every window made here, the options pop-ups (mods/options_popup.rs) and the login / worker windows that
/// mods/social_feed.rs builds itself use it.
/// It also turns off WebView2's built-in right-click menu (Back / Refresh / Save as / Print / Inspect): Electron shows no
/// native context menu (the original registers none), so a right-click only reaches the page's own `contextmenu` handlers.
#[cfg(windows)]
pub fn close_with_page(window: &WebviewWindow) {
    use webview2_com::WindowCloseRequestedEventHandler;
    let w = window.clone();
    let _ = window.with_webview(move |pw| unsafe {
        let Ok(wv) = pw.controller().CoreWebView2() else { return };
        if let Ok(settings) = wv.Settings() {
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
        }
        no_menu_mode(&w);
        crate::mods::page_ui::attach(&w, &wv);
        let mut tok = 0i64;
        let _ = wv.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                let w2 = w.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = w2.destroy();
                });
                Ok(())
            })),
            &mut tok,
        );
        reload_dead_page(&wv);
    });
}
/// The Alt key alone (or F10) put a window without a menu into Windows' invisible menu mode: until Esc or a click nothing
/// that runs on the UI thread went on (page calls, new windows). Alt+Space still opens the window menu. UI thread only.
#[cfg(windows)]
fn no_menu_mode(window: &WebviewWindow) {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    unsafe extern "system" fn hook(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _id: usize, _data: usize) -> LRESULT {
        const WM_SYSCOMMAND: u32 = 0x0112;
        const SC_KEYMENU: usize = 0xF100;
        if msg == WM_SYSCOMMAND && w.0 & 0xFFF0 == SC_KEYMENU && l.0 != 0x20 {
            return LRESULT(0);
        }
        unsafe { DefSubclassProc(h, msg, w, l) }
    }
    if let Ok(h) = window.hwnd() {
        let _ = unsafe { SetWindowSubclass(HWND(h.0 as _), Some(hook), 0x50656e6e, 0) };
    }
}
/// 4.0.16: a taskbar button for an owned window (the pop-ups). Without WS_EX_APPWINDOW Windows minimizes an owned window to a small
/// title stub at the bottom left of the screen. tao writes the extended style again on every state change (maximize ...), so the
/// bit is put back in WM_STYLECHANGING.
#[cfg(windows)]
pub fn taskbar_button(window: &WebviewWindow) {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, STYLESTRUCT, WM_STYLECHANGING, WS_EX_APPWINDOW};
    unsafe extern "system" fn hook(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _id: usize, _data: usize) -> LRESULT {
        if msg == WM_STYLECHANGING && w.0 as i32 == GWL_EXSTYLE.0 && l.0 != 0 {
            unsafe { (*(l.0 as *mut STYLESTRUCT)).styleNew |= WS_EX_APPWINDOW.0 };
        }
        unsafe { DefSubclassProc(h, msg, w, l) }
    }
    let w = window.clone();
    let _ = window.with_webview(move |_| {
        if let Ok(h) = w.hwnd() {
            let h = HWND(h.0 as _);
            unsafe {
                let _ = SetWindowSubclass(h, Some(hook), 0x50656e70, 0);
                SetWindowLongPtrW(h, GWL_EXSTYLE, GetWindowLongPtrW(h, GWL_EXSTYLE) | WS_EX_APPWINDOW.0 as isize);
            }
        }
        let _ = w.set_skip_taskbar(false); // the shell adds the button now, not at the next show
    });
}
#[cfg(not(windows))]
pub fn taskbar_button(_window: &WebviewWindow) {}
#[cfg(not(windows))]
pub fn close_with_page(_window: &WebviewWindow) {}

/// `render-process-gone` (error-log.cjs, safe-load.cjs): a dead page process goes to the error list and the page is loaded
/// again, twice at most per window. Pages of other sites (social login / worker windows) are only recorded.
/// Difference: Electron reloaded only the windows opened through safe-load; here the main window is reloaded too.
#[cfg(windows)]
unsafe fn reload_dead_page(wv: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2) {
    use webview2_com::{take_pwstr, Microsoft::Web::WebView2::Win32::*, ProcessFailedEventHandler};
    use windows62::core::Interface as _;
    let reloads = std::sync::atomic::AtomicU32::new(0);
    let mut tok = 0i64;
    let _ = wv.add_ProcessFailed(
        &ProcessFailedEventHandler::create(Box::new(move |wv, args| {
            let (Some(wv), Some(args)) = (wv, args) else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            args.ProcessFailedKind(&mut kind)?;
            if kind != COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                return Ok(());
            }
            let (mut reason, mut code) = (COREWEBVIEW2_PROCESS_FAILED_REASON::default(), 0i32);
            if let Ok(a) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
                let _ = a.Reason(&mut reason);
                let _ = a.ExitCode(&mut code);
            }
            let reason = match reason {
                COREWEBVIEW2_PROCESS_FAILED_REASON_TERMINATED => "killed",
                COREWEBVIEW2_PROCESS_FAILED_REASON_LAUNCH_FAILED => "launch-failed",
                COREWEBVIEW2_PROCESS_FAILED_REASON_OUT_OF_MEMORY => "oom",
                _ => "crashed",
            };
            let mut p = windows62::core::PWSTR::null();
            let url = if wv.Source(&mut p).is_ok() { take_pwstr(p) } else { String::new() };
            let own = url.strip_prefix("http://tauri.localhost/").map(|s| s.strip_prefix("renderer/").unwrap_or(s).to_string());
            let again = own.is_some() && reloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2;
            log(&format!("page process gone: {reason} ({code}) {url} reload={again}"));
            let page = own.unwrap_or(url);
            let msg = crate::mods::main_locale::t("en103.main.errlog.renderGone", &[("reason", reason.to_string()), ("code", code.to_string())]);
            tauri::async_runtime::spawn(async move { crate::mods::error_log::record("window", "crash", &msg, "", &page) });
            if again {
                wv.Reload()?;
            }
            Ok(())
        })),
        &mut tok,
    );
}

fn on_event(h: &Arc<Host>, w: &WebviewWindow, ev: &WindowEvent) {
    let id = win_id(w.label());
    match ev {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            // background.rs: "keep running in the background" may keep the window (it asks / hides it)
            if crate::mods::background::on_close_requested(id) {
                return;
            }
            request_close(h, id);
        }
        WindowEvent::Destroyed => {
            h.wins.lock().unwrap().remove(w.label());
            let dead: Vec<u64> = h.evals.lock().unwrap().iter().filter(|(_, e)| e.label == w.label()).map(|(k, _)| *k).collect();
            for k in dead {
                if let Some(e) = h.evals.lock().unwrap().remove(&k) {
                    let _ = e.tx.send(Err(json!({"message":"window destroyed","code":"ENOWIN"})));
                }
            }
            winev_all(h, id, "closed", None);
            set_owned(id, false);
        }
        WindowEvent::Focused(f) => winev_all(h, id, if *f { "focus" } else { "blur" }, None),
        WindowEvent::Moved(_) => winev_all(h, id, "move", Some(json!({"bounds": bounds_of(w)}))),
        WindowEvent::Resized(_) => {
            let (max, min, fs) = (
                w.is_maximized().unwrap_or(false),
                w.is_minimized().unwrap_or(false),
                w.is_fullscreen().unwrap_or(false),
            );
            let old = h.wins.lock().unwrap().get(w.label()).cloned().unwrap_or_default();
            if let Some(i) = h.wins.lock().unwrap().get_mut(w.label()) {
                i.maximized = max;
                i.minimized = min;
                i.fullscreen = fs;
            }
            if min && !old.minimized {
                winev_all(h, id, "minimize", None);
                crate::mods::background::window_event(id);
            }
            if !min && old.minimized {
                winev_all(h, id, "restore", None);
                crate::mods::background::window_event(id);
            }
            if max != old.maximized {
                winev_all(h, id, if max { "maximize" } else { "unmaximize" }, None);
                if !max && !min && !old.minimized {
                    winev_all(h, id, "restore", None);
                }
                let _ = w.eval(format!("window.__pennyWinState&&window.__pennyWinState({})", json!({"maximized": max})));
            }
            if fs != old.fullscreen {
                winev_all(h, id, if fs { "enter-full-screen" } else { "leave-full-screen" }, None);
            }
            if !min {
                winev_all(h, id, "resize", Some(json!({"bounds": bounds_of(w)})));
            }
        }
        WindowEvent::ScaleFactorChanged { .. } => {
            notify(id, "display-metrics-changed", &Value::Null);
            h.app_event("display-changed", json!({}))
        }
        _ => {}
    }
}

/// `win.eval`: runs `window.__pennyEval(id, <JSON string of code>)`, waits for penny_eval_result (30 s).
pub async fn eval(h: &Arc<Host>, a: &Value) -> R {
    let w = get_win(h, a)?;
    let code = a.get("code").and_then(|v| v.as_str()).ok_or_else(|| err("missing code"))?;
    // executeJavaScript waits for a page that is still loading (a reload lost the code: TradingAgents' symbol)
    for _ in 0..150 {
        if !h.wins.lock().unwrap().get(w.label()).is_some_and(|i| i.loading) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // host-side id (the sidecar's own `a.id` is not used on the wire to the page, so ids never collide across windows)
    let id = h.next_eval.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = tokio::sync::oneshot::channel();
    h.evals.lock().unwrap().insert(id, crate::host::EvalWait { label: w.label().to_string(), tx });
    let js = format!(
        "(window.__pennyEval?window.__pennyEval({id},{code}):window.__TAURI_INTERNALS__&&window.__TAURI_INTERNALS__.invoke('penny_eval_result',{{id:{id},ok:false,error:{{message:'shim not loaded in this page'}}}}))",
        code = serde_json::to_string(code).unwrap()
    );
    if let Err(e) = w.eval(js) {
        h.evals.lock().unwrap().remove(&id);
        return Err(err(format!("eval failed: {e}")));
    }
    match tokio::time::timeout(Duration::from_secs(30), rx).await {
        Ok(Ok(Ok(v))) => Ok(Value::String(v)),
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(_)) => Err(err("eval dropped")),
        Err(_) => {
            h.evals.lock().unwrap().remove(&id);
            Err(json!({"message":"eval timeout (30 s)","code":"ETIMEDOUT"}))
        }
    }
}

fn enc(v: Value) -> Value {
    Value::String(v.to_string())
}

/// All `win.*` ops. Returns the codec-encoded value string.
pub async fn op(h: &Arc<Host>, op: &str, a: Value) -> R {
    let ok = || Ok(enc(Value::Null));
    let e = |r: tauri::Result<()>| r.map_err(|x| err(x.to_string()));
    match op {
        "win.create" => create(h, a).await.map(enc),
        "win.eval" => eval(h, &a).await,
        "win.load" => {
            let w = get_win(h, &a)?;
            let t = resolve_target(h, &a)?.ok_or_else(|| err("missing file/url"))?;
            e(w.navigate(t.full_url()?))?;
            ok()
        }
        "win.emit" => {
            let w = get_win(h, &a)?;
            let payload = json!({"ch": a.get("ch").cloned().unwrap_or(Value::Null), "args": a.get("args").cloned().unwrap_or(json!("[]"))});
            h.app
                .emit_to(EventTarget::webview_window(w.label()), "penny-ipc", payload)
                .map_err(|x| err(x.to_string()))?;
            ok()
        }
        "win.show" => {
            let w = get_win(h, &a)?;
            let was = w.is_visible().unwrap_or(true);
            e(w.show())?;
            let _ = w.set_focus();
            if !was {
                h.winev(win_id(w.label()), "show", None);
            }
            crate::mods::background::window_event(win_id(w.label()));
            ok()
        }
        "win.hide" => {
            let w = get_win(h, &a)?;
            let was = w.is_visible().unwrap_or(false);
            e(w.hide())?;
            if was {
                h.winev(win_id(w.label()), "hide", None);
            }
            crate::mods::background::window_event(win_id(w.label()));
            ok()
        }
        "win.focus" => {
            let w = get_win(h, &a)?;
            if w.is_minimized().unwrap_or(false) {
                let _ = w.unminimize();
            }
            e(w.set_focus())?;
            ok()
        }
        "win.blur" => ok(), // no Tauri API; ignored
        "win.minimize" => e(get_win(h, &a)?.minimize()).and_then(|_| ok()),
        "win.maximize" => e(get_win(h, &a)?.maximize()).and_then(|_| ok()),
        "win.unmaximize" => e(get_win(h, &a)?.unmaximize()).and_then(|_| ok()),
        "win.restore" => {
            let w = get_win(h, &a)?;
            if w.is_minimized().unwrap_or(false) {
                e(w.unminimize())?;
            } else if w.is_maximized().unwrap_or(false) {
                e(w.unmaximize())?;
            }
            if !w.is_visible().unwrap_or(true) {
                e(w.show())?;
            }
            ok()
        }
        "win.center" => e(get_win(h, &a)?.center()).and_then(|_| ok()),
        "win.close" => {
            let w = get_win(h, &a)?;
            if boolean(&a, &["force"]).unwrap_or(false) {
                e(w.destroy())?;
            } else {
                h.winev(win_id(w.label()), "close-requested", None);
            }
            ok()
        }
        "win.destroy" => e(get_win(h, &a)?.destroy()).and_then(|_| ok()),
        "win.getBounds" => Ok(enc(bounds_of(&get_win(h, &a)?))),
        "win.setBounds" => {
            let w = get_win(h, &a)?;
            let b = a.get("bounds").cloned().unwrap_or_else(|| a.clone());
            set_bounds(&w, num(&b, "x"), num(&b, "y"), num(&b, "width"), num(&b, "height"))?;
            ok()
        }
        "win.setSize" => {
            let w = get_win(h, &a)?;
            set_bounds(&w, None, None, num(&a, "width"), num(&a, "height"))?;
            ok()
        }
        "win.setPosition" => {
            let w = get_win(h, &a)?;
            set_bounds(&w, num(&a, "x"), num(&a, "y"), None, None)?;
            ok()
        }
        "win.setMinimumSize" => {
            let w = get_win(h, &a)?;
            let (mw, mh) = (num(&a, "width").unwrap_or(0.0), num(&a, "height").unwrap_or(0.0));
            let v = if mw <= 0.0 && mh <= 0.0 { None } else { Some(LogicalSize::new(mw, mh)) };
            e(w.set_min_size(v))?;
            ok()
        }
        "win.setTitle" => e(get_win(h, &a)?.set_title(a.get("title").and_then(|v| v.as_str()).unwrap_or(""))).and_then(|_| ok()),
        "win.setAlwaysOnTop" => e(get_win(h, &a)?.set_always_on_top(boolean(&a, &["flag", "value"]).unwrap_or(false))).and_then(|_| ok()),
        "win.setSkipTaskbar" => e(get_win(h, &a)?.set_skip_taskbar(boolean(&a, &["flag", "skip", "value"]).unwrap_or(false))).and_then(|_| ok()),
        "win.setFullScreen" => e(get_win(h, &a)?.set_fullscreen(boolean(&a, &["flag", "value"]).unwrap_or(false))).and_then(|_| ok()),
        "win.isMaximized" => Ok(enc(json!(get_win(h, &a)?.is_maximized().unwrap_or(false)))),
        "win.isMinimized" => Ok(enc(json!(get_win(h, &a)?.is_minimized().unwrap_or(false)))),
        "win.isVisible" => Ok(enc(json!(get_win(h, &a)?.is_visible().unwrap_or(false)))),
        "win.isFocused" => Ok(enc(json!(get_win(h, &a)?.is_focused().unwrap_or(false)))),
        "win.isFullScreen" => Ok(enc(json!(get_win(h, &a)?.is_fullscreen().unwrap_or(false)))),
        "win.setOverlay" => {
            let w = get_win(h, &a)?;
            let ov = a.get("overlay").cloned().unwrap_or(Value::Null);
            let ov = if ov == Value::Bool(false) { Value::Null } else { ov };
            e(w.eval(format!("window.__pennySetOverlay&&window.__pennySetOverlay({ov})")))?;
            ok()
        }
        "win.setIcon" => ok(),
        "win.setBackgroundColor" => {
            let w = get_win(h, &a)?;
            let c = a.get("color").or_else(|| a.get("backgroundColor")).and_then(|v| v.as_str()).and_then(parse_color);
            e(w.set_background_color(c))?;
            ok()
        }
        "win.setZoomFactor" => e(get_win(h, &a)?.set_zoom(num(&a, "factor").unwrap_or(1.0))).and_then(|_| ok()),
        "win.reload" => e(get_win(h, &a)?.reload()).and_then(|_| ok()),
        // 4.0.16: devtools only in dev-control / debug builds (the tauri "devtools" feature is off in installers)
        #[cfg(any(debug_assertions, feature = "dev-control"))]
        "win.openDevTools" => {
            get_win(h, &a)?.open_devtools();
            ok()
        }
        "win.capture" => Err(json!({"message":"unsupported: win.capture (stage 0)","code":"unsupported"})),
        _ => Err(json!({"message": format!("unsupported op {op}"), "code":"unsupported"})),
    }
}
