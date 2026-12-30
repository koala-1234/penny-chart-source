//! Developer remote control for the `verify-*` self-checks (RUST-PORT-PLAN 12.5: they keep working in the Tauri edition).
//! Replaces what `main.cjs` did with the Electron `win` object (`--verify-ui`, ...): the Node dev runner
//! `tools/tauri-verify.cjs` starts `penny-chart-rust.exe --dev-control <port> --dev-verify <name>`, connects here and
//! gives the UNCHANGED `verify-*.cjs` script a fake `win` whose calls become requests to this module.
//!
//! OFF unless the exe was started with `--dev-control <port>` (0 = any free port). Then:
//! - listens on 127.0.0.1 only; prints one stdout line `PENNY_DEV_CONTROL {"port":p,"token":t?}`;
//! - token: `PENNY_DEV_TOKEN` env (runner-chosen, not printed) or 32 random hex bytes (printed);
//! - protocol: NDJSON over TCP. First line `{"auth":"<token>"}` (else `{"error":"auth"}` + close). Then requests
//!   `{"id":n,"op":"...",...}` -> `{"id":n,"ok":true,"value":...}` / `{"id":n,"ok":false,"error":{"message","code?"}}`.
//!   Requests run concurrently (a long `eval` does not block `capture`); ordering of input events is the runner's job.
//!   Pushed events (no id): `{"event":"console","win":id,"level":3,"message"}`, `{"event":"load","win":id,"state":"start|finish"}`,
//!   `{"event":"windows","list":[...]}` (on change), `{"event":"will-download",...}`, `{"event":"download",...}`.
//! Ops: ping, windows, eval, capture, input, translate-input, reload, window (setSize/show/focus/...), download-listen,
//! download-resolve, console (buffered errors), cdp (raw DevTools call), quit.
//!
//! How (WebView2, no remote-debugging port): `ICoreWebView2::CallDevToolsProtocolMethod`
//! - `eval` = `Runtime.evaluate {awaitPromise, returnByValue}` (Electron `executeJavaScript` semantics: awaits promises,
//!   value by copy, waits while the page is loading like Electron's `waitTillCanExecuteJavaScript`);
//! - `input` = `Input.dispatchKeyEvent` / `Input.dispatchMouseEvent` from Electron `sendInputEvent` objects
//!   (Electron rule kept: an upper-case letter / shifted symbol as keyCode adds Shift);
//! - renderer errors = `Runtime.consoleAPICalled` (type error), `Runtime.exceptionThrown` ("Uncaught ..."),
//!   `Log.entryAdded` level error (network "Failed to load resource") = Electron `console-message` level 3;
//! - `capture` = `CapturePreview` through `chart_capture::grab_window` (whole page), cropped for a DIP rect;
//! - downloads = `ICoreWebView2_4::add_DownloadStarting` with a deferral, so the runner's `will-download` listener
//!   can call `item.setSavePath()` before the file is written (Electron's synchronous callback order).
//! Known differences: windows are attached by a 100 ms poll, so console errors of the first ~100 ms of a new window
//! can be missed (Electron attached before loadURL); console text for object arguments is the DevTools description
//! (`Object`, `Error: x\n at ...`), not Chrome's `[object Object]`; `window setSize` sets the client size (Tauri),
//! Electron set the outer size (same for the app's frameless windows).
//! Headless contract (`--ipc-harness` + `PENNY_S10_TEST=1`): `__test:devctl` (one request, no app), `__test:devctl-listen`
//! (real TCP server, no app), `__test:devctl-emit` (push an event): `rust-host/tests/contract-s10-devctl.cjs`.
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::AppHandle;

// ---------------------------------------------------------------- argv / mode

fn argv_value(flag: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == flag).map(|i| a.get(i + 1).cloned().unwrap_or_default())
}

/// 4.0.16 (code review): true only in builds made with `--features dev-control` (tests, development) or debug builds.
/// Release installers are built without it, so `--dev-control` and the `--verify*`/`--smoke*`/`--probe*` test hooks
/// do nothing there: a changed shortcut or another local program cannot open the remote control (JS eval + CDP).
pub const ENABLED: bool = cfg!(any(debug_assertions, feature = "dev-control"));

/// `--dev-control <port>`: Some(port) when the remote control is requested (bad/missing port = 0 = any).
pub fn requested_port() -> Option<u16> {
    if !ENABLED {
        return None;
    }
    argv_value("--dev-control").map(|p| p.parse().unwrap_or(0))
}

/// `--dev-verify <name>` (only together with `--dev-control`): which main.cjs `--verify-<name>` run this is.
/// main.rs uses it for the per-flag setup main.cjs did (temp profile, no splash, mock confirm, ...).
pub fn verify_name() -> Option<String> {
    requested_port()?;
    argv_value("--dev-verify").filter(|s| !s.is_empty())
}

/// The connected runner answers downloads itself (`will-download`).
pub fn downloads_taken() -> bool {
    DOWNLOAD_LISTEN.load(Ordering::SeqCst)
}

/// `app:test-mode` of main.cjs: any `--verify*` / `--smoke*` / `--probe*` argument, or a dev-control verify run.
pub fn test_mode() -> bool {
    ENABLED
        && (std::env::args().skip(1).any(|a| a.starts_with("--verify") || a.starts_with("--smoke") || a.starts_with("--probe")) || verify_name().is_some())
}

fn harness_test(ctx: &Ctx) -> bool {
    ctx.app.is_none() && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1")
}

// ---------------------------------------------------------------- shared state

/// Event bus to every authenticated connection.
fn bus() -> &'static tokio::sync::broadcast::Sender<Value> {
    static B: OnceLock<tokio::sync::broadcast::Sender<Value>> = OnceLock::new();
    B.get_or_init(|| tokio::sync::broadcast::channel(4096).0)
}

fn push(ev: Value) {
    if let Some(m) = ev.get("event").and_then(|v| v.as_str()) {
        if m == "console" {
            let mut log = console_log().lock().unwrap();
            let seq = log.0 + 1;
            log.0 = seq;
            let mut e = ev.clone();
            e["seq"] = json!(seq);
            log.1.push(e);
            if log.1.len() > 2000 {
                log.1.remove(0);
            }
        }
    }
    let _ = bus().send(ev);
}

fn console_log() -> &'static Mutex<(u64, Vec<Value>)> {
    static L: OnceLock<Mutex<(u64, Vec<Value>)>> = OnceLock::new();
    L.get_or_init(|| Mutex::new((0, Vec::new())))
}

#[derive(Default, Clone)]
struct WinState {
    loading: bool,
    zoom: f64,
}

fn states() -> &'static Mutex<HashMap<String, WinState>> {
    static S: OnceLock<Mutex<HashMap<String, WinState>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

static DOWNLOAD_LISTEN: AtomicBool = AtomicBool::new(false);
static NEXT_DOWNLOAD: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------- pure helpers (tested headless)

pub fn err(message: impl Into<String>, code: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("message".into(), json!(message.into()));
    if let Some(c) = code {
        m.insert("code".into(), json!(c));
    }
    Value::Object(m)
}

/// Constant-time token check of the first line.
pub fn check_auth(line: &str, token: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return false };
    let Some(given) = v.get("auth").and_then(|x| x.as_str()) else { return false };
    let (a, b) = (given.as_bytes(), token.as_bytes());
    if a.len() != b.len() || token.is_empty() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Window label from `win` (number id -> `w<id>`, or a label string).
pub fn win_label(req: &Value) -> Result<String, Value> {
    match req.get("win") {
        Some(Value::Number(n)) => n.as_u64().map(crate::wins::label).ok_or_else(|| err("bad win", Some("EINVAL"))),
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(err("missing win", Some("EINVAL"))),
    }
}

fn modifier_bits(mods: Option<&Value>) -> (i64, bool) {
    let mut bits = 0;
    let mut shift = false;
    if let Some(Value::Array(a)) = mods {
        for m in a.iter().filter_map(|m| m.as_str()) {
            match m.to_ascii_lowercase().as_str() {
                "alt" | "option" => bits |= 1,
                "control" | "ctrl" => bits |= 2,
                "meta" | "cmd" | "command" | "super" => bits |= 4,
                "shift" => {
                    bits |= 8;
                    shift = true
                }
                _ => {}
            }
        }
    }
    (bits, shift)
}

/// Electron accelerator key name -> (DOM key, DOM code, Windows VK, shifted-by-name, printable text).
pub fn key_info(name: &str) -> Result<(String, String, i64, bool, Option<String>), String> {
    let named = |k: &str, c: &str, vk: i64| Ok((k.to_string(), c.to_string(), vk, false, None));
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "escape" | "esc" => return named("Escape", "Escape", 0x1B),
        "enter" | "return" => return Ok(("Enter".into(), "Enter".into(), 0x0D, false, Some("\r".into()))),
        "tab" => return named("Tab", "Tab", 0x09),
        "space" => return Ok((" ".into(), "Space".into(), 0x20, false, Some(" ".into()))),
        "backspace" => return named("Backspace", "Backspace", 0x08),
        "delete" | "del" => return named("Delete", "Delete", 0x2E),
        "insert" => return named("Insert", "Insert", 0x2D),
        "home" => return named("Home", "Home", 0x24),
        "end" => return named("End", "End", 0x23),
        "pageup" => return named("PageUp", "PageUp", 0x21),
        "pagedown" => return named("PageDown", "PageDown", 0x22),
        "left" => return named("ArrowLeft", "ArrowLeft", 0x25),
        "up" => return named("ArrowUp", "ArrowUp", 0x26),
        "right" => return named("ArrowRight", "ArrowRight", 0x27),
        "down" => return named("ArrowDown", "ArrowDown", 0x28),
        "plus" => return Ok(("+".into(), "Equal".into(), 0xBB, true, Some("+".into()))),
        "shift" => return named("Shift", "ShiftLeft", 0x10),
        "control" | "ctrl" => return named("Control", "ControlLeft", 0x11),
        "alt" => return named("Alt", "AltLeft", 0x12),
        "meta" | "super" | "cmd" | "command" => return named("Meta", "MetaLeft", 0x5B),
        _ => {}
    }
    if lower.len() >= 2 && lower.starts_with('f') {
        if let Ok(n) = lower[1..].parse::<i64>() {
            if (1..=24).contains(&n) {
                return named(&format!("F{n}"), &format!("F{n}"), 0x6F + n);
            }
        }
    }
    let mut chars = name.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return Err(format!("unknown keyCode {name}")) };
    if c.is_ascii_alphabetic() {
        let up = c.to_ascii_uppercase();
        return Ok((c.to_string(), format!("Key{up}"), up as i64, c.is_ascii_uppercase(), Some(c.to_string())));
    }
    if c.is_ascii_digit() {
        return Ok((c.to_string(), format!("Digit{c}"), c as i64, false, Some(c.to_string())));
    }
    // US layout symbols: (char, code, vk, shifted)
    const SYM: &[(char, &str, i64, bool)] = &[
        ('-', "Minus", 0xBD, false), ('_', "Minus", 0xBD, true), ('=', "Equal", 0xBB, false), ('+', "Equal", 0xBB, true),
        ('[', "BracketLeft", 0xDB, false), ('{', "BracketLeft", 0xDB, true), (']', "BracketRight", 0xDD, false), ('}', "BracketRight", 0xDD, true),
        ('\\', "Backslash", 0xDC, false), ('|', "Backslash", 0xDC, true), (';', "Semicolon", 0xBA, false), (':', "Semicolon", 0xBA, true),
        ('\'', "Quote", 0xDE, false), ('"', "Quote", 0xDE, true), (',', "Comma", 0xBC, false), ('<', "Comma", 0xBC, true),
        ('.', "Period", 0xBE, false), ('>', "Period", 0xBE, true), ('/', "Slash", 0xBF, false), ('?', "Slash", 0xBF, true),
        ('`', "Backquote", 0xC0, false), ('~', "Backquote", 0xC0, true), ('!', "Digit1", 0x31, true), ('@', "Digit2", 0x32, true),
        ('#', "Digit3", 0x33, true), ('$', "Digit4", 0x34, true), ('%', "Digit5", 0x35, true), ('^', "Digit6", 0x36, true),
        ('&', "Digit7", 0x37, true), ('*', "Digit8", 0x38, true), ('(', "Digit9", 0x39, true), (')', "Digit0", 0x30, true),
        (' ', "Space", 0x20, false),
    ];
    if let Some((ch, code, vk, sh)) = SYM.iter().find(|s| s.0 == c) {
        return Ok((ch.to_string(), code.to_string(), *vk, *sh, Some(ch.to_string())));
    }
    // any other character: text only (IME-like)
    Ok((c.to_string(), String::new(), 0, false, Some(c.to_string())))
}

fn num(ev: &Value, k: &str) -> f64 {
    ev.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

/// Electron `sendInputEvent` object -> DevTools calls `[{method, params}]`.
pub fn input_to_cdp(ev: &Value) -> Result<Vec<Value>, String> {
    let t = ev.get("type").and_then(|v| v.as_str()).ok_or("input event without type")?;
    let (mut bits, _) = modifier_bits(ev.get("modifiers"));
    match t {
        "keyDown" | "keyUp" | "char" => {
            let kc = ev.get("keyCode").and_then(|v| v.as_str()).ok_or("key event without keyCode")?;
            let (key, code, vk, shifted, text) = key_info(kc)?;
            if shifted {
                bits |= 8;
            }
            let mut p = json!({"modifiers": bits, "key": key, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk});
            match t {
                "keyDown" => p["type"] = json!("rawKeyDown"),
                "keyUp" => p["type"] = json!("keyUp"),
                _ => {
                    p["type"] = json!("char");
                    let tx = text.unwrap_or(key);
                    p["text"] = json!(tx);
                    p["unmodifiedText"] = json!(tx);
                }
            }
            if code.is_empty() {
                p.as_object_mut().unwrap().remove("code");
            }
            Ok(vec![json!({"method": "Input.dispatchKeyEvent", "params": p})])
        }
        "mouseDown" | "mouseUp" | "mouseMove" | "mouseEnter" | "mouseLeave" | "mouseWheel" | "contextMenu" => {
            let (x, y) = (num(ev, "x"), num(ev, "y"));
            let button = ev.get("button").and_then(|v| v.as_str()).unwrap_or(if t == "mouseMove" { "none" } else { "left" });
            let button = if matches!(button, "left" | "middle" | "right" | "none" | "back" | "forward") { button } else { "left" };
            let click = ev.get("clickCount").and_then(|v| v.as_i64()).unwrap_or(1);
            let p = match t {
                "mouseDown" => json!({"type":"mousePressed","x":x,"y":y,"button":button,"clickCount":click,"modifiers":bits}),
                "mouseUp" => json!({"type":"mouseReleased","x":x,"y":y,"button":button,"clickCount":click,"modifiers":bits}),
                "mouseWheel" => {
                    // Electron: positive deltaY scrolls up (wheel ticks); DevTools: positive deltaY scrolls down
                    json!({"type":"mouseWheel","x":x,"y":y,"deltaX":-num(ev,"deltaX"),"deltaY":-num(ev,"deltaY"),"modifiers":bits})
                }
                "contextMenu" => {
                    return Ok(vec![
                        json!({"method":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":x,"y":y,"button":"right","clickCount":1,"modifiers":bits}}),
                        json!({"method":"Input.dispatchMouseEvent","params":{"type":"mouseReleased","x":x,"y":y,"button":"right","clickCount":1,"modifiers":bits}}),
                    ])
                }
                _ => json!({"type":"mouseMoved","x":x,"y":y,"button":button,"modifiers":bits}),
            };
            Ok(vec![json!({"method": "Input.dispatchMouseEvent", "params": p})])
        }
        other => Err(format!("unsupported input event type {other}")),
    }
}

fn remote_text(o: &Value) -> String {
    if let Some(v) = o.get("value") {
        return match v {
            Value::String(s) => s.clone(),
            Value::Null => "null".into(),
            other => other.to_string(),
        };
    }
    if let Some(u) = o.get("unserializableValue").and_then(|v| v.as_str()) {
        return u.to_string();
    }
    match o.get("type").and_then(|v| v.as_str()) {
        Some("undefined") => "undefined".into(),
        _ => o.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string(),
    }
}

/// DevTools event -> Electron `console-message` level 3 text, or None when it is not an error.
pub fn error_text(method: &str, p: &Value) -> Option<String> {
    match method {
        "Runtime.consoleAPICalled" => {
            (p.get("type").and_then(|v| v.as_str()) == Some("error")).then(|| {
                p.get("args").and_then(|a| a.as_array()).map(|a| a.iter().map(remote_text).collect::<Vec<_>>().join(" ")).unwrap_or_default()
            })
        }
        "Runtime.exceptionThrown" => {
            let d = p.get("exceptionDetails")?;
            let text = d.get("text").and_then(|v| v.as_str()).unwrap_or("Uncaught");
            let ex = d.get("exception").map(remote_text).unwrap_or_default();
            let first = ex.split("\n    at ").next().unwrap_or("").trim_end().to_string();
            Some(if first.is_empty() { text.to_string() } else { format!("{text} {first}") })
        }
        "Log.entryAdded" => {
            let e = p.get("entry")?;
            let src = e.get("source").and_then(|v| v.as_str()).unwrap_or("");
            (e.get("level").and_then(|v| v.as_str()) == Some("error") && src != "javascript" && src != "console-api")
                .then(|| e.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string())
        }
        _ => None,
    }
}

/// `Runtime.evaluate` reply -> `{value}` | `{undefined:true}` | `{unserializable:"NaN"}`, or the thrown error.
pub fn eval_result(reply: &Value) -> Result<Value, Value> {
    if let Some(d) = reply.get("exceptionDetails") {
        let ex = d.get("exception").cloned().unwrap_or(Value::Null);
        let class = ex.get("className").and_then(|v| v.as_str()).unwrap_or("");
        let mut msg = if ex.get("value").is_some() || ex.get("unserializableValue").is_some() {
            remote_text(&ex)
        } else {
            ex.get("description").and_then(|v| v.as_str()).map(str::to_string).unwrap_or_else(|| d.get("text").and_then(|v| v.as_str()).unwrap_or("Script failed to execute").to_string())
        };
        let stack = msg.clone();
        if let Some(i) = msg.find("\n    at ") {
            msg.truncate(i);
        }
        let prefix = format!("{class}: ");
        let mut name = Value::Null;
        if !class.is_empty() && msg.starts_with(&prefix) {
            msg = msg[prefix.len()..].to_string();
            name = json!(class);
        }
        return Err(json!({"message": msg, "name": name, "stack": stack}));
    }
    let r = reply.get("result").cloned().unwrap_or(Value::Null);
    if let Some(v) = r.get("value") {
        return Ok(json!({"value": v}));
    }
    if let Some(u) = r.get("unserializableValue") {
        return Ok(json!({"unserializable": u}));
    }
    Ok(json!({"undefined": true}))
}

// ---------------------------------------------------------------- WebView2 glue

#[cfg(windows)]
mod wv2 {
    use super::{push, states, DOWNLOAD_LISTEN, NEXT_DOWNLOAD};
    use serde_json::{json, Value};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{take_pwstr, CallDevToolsProtocolMethodCompletedHandler, DevToolsProtocolEventReceivedEventHandler, DownloadStartingEventHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler, StateChangedEventHandler};
    use windows62::core::{Interface, HSTRING, PCWSTR, PWSTR};

    thread_local! {
        /// Download deferrals waiting for the runner's `setSavePath` (UI thread only: COM objects are not Send).
        static PENDING: RefCell<HashMap<u64, (ICoreWebView2DownloadStartingEventArgs, ICoreWebView2Deferral)>> = RefCell::new(HashMap::new());
        /// Keeps event receivers / download operations alive.
        static KEEP: RefCell<Vec<windows62::core::IUnknown>> = const { RefCell::new(Vec::new()) };
    }

    fn id_of(label: &str) -> u64 {
        crate::wins::win_id(label)
    }

    pub async fn cdp(win: &tauri::WebviewWindow, method: &str, params: &Value) -> Result<Value, String> {
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
        let (m, p) = (method.to_string(), params.to_string());
        win.with_webview(move |pw| unsafe {
            let wv = match pw.controller().CoreWebView2() {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |hr, json| {
                let _ = tx.send(hr.map(|_| json).map_err(|e| e.to_string()));
                Ok(())
            }));
            let (hm, hp) = (HSTRING::from(m.as_str()), HSTRING::from(p.as_str()));
            let _ = wv.CallDevToolsProtocolMethod(PCWSTR(hm.as_ptr()), PCWSTR(hp.as_ptr()), &handler);
        })
        .map_err(|e| e.to_string())?;
        let text = rx.await.map_err(|_| format!("{method} failed (window gone)"))??;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    pub async fn zoom(win: &tauri::WebviewWindow) -> f64 {
        let (tx, rx) = tokio::sync::oneshot::channel::<f64>();
        let _ = win.with_webview(move |pw| unsafe {
            let mut z = 1.0f64;
            if pw.controller().ZoomFactor(&mut z).is_err() || !(z > 0.0) {
                z = 1.0;
            }
            let _ = tx.send(z);
        });
        rx.await.unwrap_or(1.0)
    }

    unsafe fn pwstr_json(f: impl FnOnce(&mut PWSTR) -> windows62::core::Result<()>) -> Value {
        let mut p = PWSTR::null();
        if f(&mut p).is_err() {
            return Value::Null;
        }
        let s = take_pwstr(p);
        serde_json::from_str(&s).unwrap_or(Value::Null)
    }

    /// Hooks one window: navigation state, DevTools error events, downloads. Runs on the UI thread.
    pub fn attach(win: &tauri::WebviewWindow) {
        let label = win.label().to_string();
        let _ = win.with_webview(move |pw| unsafe {
            let Ok(wv) = pw.controller().CoreWebView2() else { return };
            let id = id_of(&label);
            let mut tok = 0i64;
            let l1 = label.clone();
            let _ = wv.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, _| {
                    if let Some(s) = states().lock().unwrap().get_mut(&l1) {
                        s.loading = true;
                    }
                    push(json!({"event":"load","win":id,"state":"start"}));
                    Ok(())
                })),
                &mut tok,
            );
            let l2 = label.clone();
            let _ = wv.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, _| {
                    if let Some(s) = states().lock().unwrap().get_mut(&l2) {
                        s.loading = false;
                    }
                    push(json!({"event":"load","win":id,"state":"finish"}));
                    Ok(())
                })),
                &mut tok,
            );
            for ev in ["Runtime.consoleAPICalled", "Runtime.exceptionThrown", "Log.entryAdded"] {
                let h = HSTRING::from(ev);
                let Ok(rcv) = wv.GetDevToolsProtocolEventReceiver(PCWSTR(h.as_ptr())) else { continue };
                let _ = rcv.add_DevToolsProtocolEventReceived(
                    &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
                        if let Some(a) = args {
                            let p = pwstr_json(|o| a.ParameterObjectAsJson(o));
                            if let Some(message) = super::error_text(ev, &p) {
                                push(json!({"event":"console","win":id,"level":3,"message":message,"source":ev}));
                            }
                        }
                        Ok(())
                    })),
                    &mut tok,
                );
                if let Ok(u) = rcv.cast::<windows62::core::IUnknown>() {
                    KEEP.with(|k| k.borrow_mut().push(u));
                }
            }
            for m in ["Runtime.enable", "Log.enable"] {
                let (hm, hp) = (HSTRING::from(m), HSTRING::from("{}"));
                let noop = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
                let _ = wv.CallDevToolsProtocolMethod(PCWSTR(hm.as_ptr()), PCWSTR(hp.as_ptr()), &noop);
            }
            if let Ok(wv4) = wv.cast::<ICoreWebView2_4>() {
                let _ = wv4.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                        let Some(a) = args else { return Ok(()) };
                        if !DOWNLOAD_LISTEN.load(Ordering::SeqCst) {
                            return Ok(());
                        }
                        let n = NEXT_DOWNLOAD.fetch_add(1, Ordering::SeqCst);
                        let mut url = String::new();
                        let mut suggested = String::new();
                        if let Ok(op) = a.DownloadOperation() {
                            let mut p = PWSTR::null();
                            if op.Uri(&mut p).is_ok() {
                                url = take_pwstr(p);
                            }
                            watch_operation(&op, id, n);
                        }
                        let mut p = PWSTR::null();
                        if a.ResultFilePath(&mut p).is_ok() {
                            suggested = take_pwstr(p);
                        }
                        if let Ok(d) = a.GetDeferral() {
                            PENDING.with(|m| m.borrow_mut().insert(n, (a.clone(), d)));
                            push(json!({"event":"will-download","win":id,"id":n,"url":url,"suggested":suggested}));
                        }
                        Ok(())
                    })),
                    &mut tok,
                );
            }
        });
    }

    unsafe fn watch_operation(op: &ICoreWebView2DownloadOperation, win: u64, n: u64) {
        let mut tok = 0i64;
        let _ = op.add_StateChanged(
            &StateChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(o) = sender {
                    let mut st = COREWEBVIEW2_DOWNLOAD_STATE::default();
                    let _ = o.State(&mut st);
                    let mut p = PWSTR::null();
                    let path = if o.ResultFilePath(&mut p).is_ok() { take_pwstr(p) } else { String::new() };
                    let state = if st == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                        "completed"
                    } else if st == COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED {
                        "interrupted"
                    } else {
                        "progressing"
                    };
                    push(json!({"event":"download","win":win,"id":n,"state":state,"path":path}));
                }
                Ok(())
            })),
            &mut tok,
        );
        if let Ok(u) = op.cast::<windows62::core::IUnknown>() {
            KEEP.with(|k| k.borrow_mut().push(u));
        }
    }

    /// Finishes a deferred download: `path` = where to save (None = default location). UI thread.
    pub fn resolve_download(n: u64, path: Option<String>, cancel: bool) {
        let Some((a, d)) = PENDING.with(|m| m.borrow_mut().remove(&n)) else { return };
        unsafe {
            if cancel {
                let _ = a.SetCancel(true);
            } else if let Some(p) = path {
                let h = HSTRING::from(p.as_str());
                let _ = a.SetResultFilePath(PCWSTR(h.as_ptr()));
            }
            let _ = a.SetHandled(true); // no download flyout (Electron shows none either once a path is set)
            let _ = d.Complete();
        }
    }
}

// ---------------------------------------------------------------- request handling

fn get_win(app: Option<&AppHandle>, req: &Value) -> Result<tauri::WebviewWindow, Value> {
    let label = win_label(req)?;
    let Some(app) = app else { return Err(err(format!("no window {label}"), Some("ENOWIN"))) };
    use tauri::Manager as _;
    app.get_webview_window(&label).ok_or_else(|| err(format!("no window {label}"), Some("ENOWIN")))
}

fn describe(w: &tauri::WebviewWindow, zoom: f64) -> Value {
    let sf = w.scale_factor().unwrap_or(1.0);
    let pos = w.outer_position().map(|p| p.to_logical::<f64>(sf)).ok();
    let size = w.outer_size().map(|s| s.to_logical::<f64>(sf)).ok();
    let inner = w.inner_size().map(|s| s.to_logical::<f64>(sf)).ok();
    let label = w.label().to_string();
    let loading = states().lock().unwrap().get(&label).map(|s| s.loading).unwrap_or(false);
    json!({
        "id": crate::wins::win_id(&label), "label": label,
        "url": w.url().map(|u| u.to_string()).unwrap_or_default(),
        "title": w.title().unwrap_or_default(),
        "visible": w.is_visible().unwrap_or(false), "focused": w.is_focused().unwrap_or(false),
        "minimized": w.is_minimized().unwrap_or(false), "maximized": w.is_maximized().unwrap_or(false),
        "fullscreen": w.is_fullscreen().unwrap_or(false), "resizable": w.is_resizable().unwrap_or(true),
        "minimizable": w.is_minimizable().unwrap_or(true), "maximizable": w.is_maximizable().unwrap_or(true),
        "closable": w.is_closable().unwrap_or(true), "alwaysOnTop": w.is_always_on_top().unwrap_or(false),
        "bounds": {"x": pos.map(|p| p.x.round()), "y": pos.map(|p| p.y.round()), "width": size.map(|s| s.width.round()), "height": size.map(|s| s.height.round())},
        "content": {"width": inner.map(|s| s.width.round()), "height": inner.map(|s| s.height.round())},
        "zoom": zoom, "loading": loading, "scale": sf,
    })
}

pub fn list_windows(app: Option<&AppHandle>) -> Value {
    let Some(app) = app else { return json!([]) };
    use tauri::Manager as _;
    let mut v: Vec<(u64, Value)> = app
        .webview_windows()
        .values()
        .map(|w| {
            let z = states().lock().unwrap().get(w.label()).map(|s| s.zoom).filter(|z| *z > 0.0).unwrap_or(1.0);
            (crate::wins::win_id(w.label()), describe(w, z))
        })
        .collect();
    v.sort_by_key(|x| x.0);
    Value::Array(v.into_iter().map(|x| x.1).collect())
}

#[cfg(windows)]
async fn eval(w: &tauri::WebviewWindow, code: &str, user_gesture: bool) -> Result<Value, Value> {
    // Electron waits while the main frame is loading (`waitTillCanExecuteJavaScript`)
    for _ in 0..600 {
        let loading = states().lock().unwrap().get(w.label()).map(|s| s.loading).unwrap_or(false);
        if !loading {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let params = json!({"expression": code, "awaitPromise": true, "returnByValue": true, "userGesture": user_gesture});
    let mut last = String::new();
    for _ in 0..50 {
        match wv2::cdp(w, "Runtime.evaluate", &params).await {
            Ok(reply) => return eval_result(&reply),
            // the document was replaced while evaluating (reload / navigation): try again in the new one
            Err(e) if e.contains("context") || e.contains("Inspected target navigated") => {
                last = e;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(e) => return Err(err(e, None)),
        }
    }
    Err(err(last, None))
}

/// One request. `app` None = headless (contract test): window ops answer ENOWIN.
pub async fn handle(app: Option<&AppHandle>, req: &Value) -> Result<Value, Value> {
    let op = req.get("op").and_then(|v| v.as_str()).ok_or_else(|| err("missing op", Some("EINVAL")))?;
    match op {
        "ping" => Ok(json!({"pong": true, "version": env!("CARGO_PKG_VERSION"), "verify": verify_name()})),
        "windows" => Ok(list_windows(app)),
        "translate-input" => input_to_cdp(req.get("event").unwrap_or(&Value::Null)).map(Value::Array).map_err(|e| err(e, Some("EINVAL"))),
        "console" => {
            let since = req.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
            let log = console_log().lock().unwrap();
            Ok(Value::Array(log.1.iter().filter(|e| e["seq"].as_u64().unwrap_or(0) > since).cloned().collect()))
        }
        "download-listen" => {
            DOWNLOAD_LISTEN.store(req.get("on").and_then(|v| v.as_bool()).unwrap_or(true), Ordering::SeqCst);
            Ok(json!(DOWNLOAD_LISTEN.load(Ordering::SeqCst)))
        }
        "download-resolve" => {
            let n = req.get("id").and_then(|v| v.as_u64()).ok_or_else(|| err("missing id", Some("EINVAL")))?;
            let path = req.get("path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
            if let Some(p) = &path {
                if !std::path::Path::new(p).is_absolute() {
                    return Err(err("download path must be absolute", Some("EINVAL")));
                }
            }
            let cancel = req.get("cancel").and_then(|v| v.as_bool()).unwrap_or(false);
            let Some(app) = app else { return Err(err("no app", Some("ENOWIN"))) };
            #[cfg(windows)]
            {
                let _ = app.run_on_main_thread(move || wv2::resolve_download(n, path, cancel));
            }
            #[cfg(not(windows))]
            let _ = (app, path, cancel);
            Ok(Value::Null)
        }
        "quit" => {
            let code = req.get("code").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let Some(app) = app.cloned() else { return Err(err("no app", Some("ENOWIN"))) };
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                app.exit(code);
            });
            Ok(Value::Null)
        }
        "eval" | "capture" | "input" | "reload" | "window" | "cdp" => {
            // argument checks first so the headless contract sees the same errors as the app
            match op {
                "eval" if req.get("code").and_then(|v| v.as_str()).is_none() => return Err(err("missing code", Some("EINVAL"))),
                "input" => {
                    input_to_cdp(req.get("event").unwrap_or(&Value::Null)).map_err(|e| err(e, Some("EINVAL")))?;
                }
                "window" if req.get("action").and_then(|v| v.as_str()).is_none() => return Err(err("missing action", Some("EINVAL"))),
                "cdp" if req.get("method").and_then(|v| v.as_str()).is_none() => return Err(err("missing method", Some("EINVAL"))),
                _ => {}
            }
            let w = get_win(app, req)?;
            win_op(op, &w, req).await
        }
        other => Err(err(format!("unknown op {other}"), Some("EINVAL"))),
    }
}

#[cfg(not(windows))]
async fn win_op(_op: &str, _w: &tauri::WebviewWindow, _req: &Value) -> Result<Value, Value> {
    Err(err("dev control needs WebView2 (Windows)", Some("unsupported")))
}

#[cfg(windows)]
async fn win_op(op: &str, w: &tauri::WebviewWindow, req: &Value) -> Result<Value, Value> {
    use base64::Engine as _;
    let e = |r: tauri::Result<()>| r.map(|_| Value::Null).map_err(|x| err(x.to_string(), None));
    match op {
        "eval" => eval(w, req["code"].as_str().unwrap_or(""), req.get("userGesture").and_then(|v| v.as_bool()).unwrap_or(false)).await,
        "cdp" => wv2::cdp(w, req["method"].as_str().unwrap_or(""), req.get("params").unwrap_or(&json!({}))).await.map_err(|x| err(x, None)),
        "input" => {
            for call in input_to_cdp(&req["event"]).map_err(|x| err(x, Some("EINVAL")))? {
                wv2::cdp(w, call["method"].as_str().unwrap_or(""), &call["params"]).await.map_err(|x| err(x, None))?;
            }
            Ok(Value::Null)
        }
        "reload" => {
            // loading at once, like Electron: an eval sent right after reload() waits for the new document
            if let Some(s) = states().lock().unwrap().get_mut(w.label()) {
                s.loading = true;
            }
            let r = if req.get("ignoreCache").and_then(|v| v.as_bool()).unwrap_or(false) {
                wv2::cdp(w, "Page.reload", &json!({"ignoreCache": true})).await.map(|_| ()).map_err(|x| err(x, None))
            } else {
                w.reload().map_err(|x| err(x.to_string(), None))
            };
            if r.is_err() {
                if let Some(s) = states().lock().unwrap().get_mut(w.label()) {
                    s.loading = false;
                }
            }
            r.map(|_| Value::Null)
        }
        "capture" => {
            let shot = mods_chart_capture_grab(w).await.map_err(|x| err(x, None))?;
            let (png, width, height) = match req.get("rect").filter(|r| r.is_object()) {
                None => shot,
                Some(r) => {
                    let sf = w.scale_factor().unwrap_or(1.0);
                    let g = |k: &str| (r.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0) * sf).round().max(0.0) as u32;
                    let s = super::chart_capture::crop_png(&shot.0, g("x"), g("y"), g("width"), g("height")).map_err(|x| err(x, None))?;
                    (s.png, s.width, s.height)
                }
            };
            Ok(json!({"png": base64::engine::general_purpose::STANDARD.encode(&png), "width": width, "height": height}))
        }
        "window" => {
            use tauri::{LogicalPosition, LogicalSize};
            let a = req["action"].as_str().unwrap_or("");
            let args = req.get("args").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let n = |i: usize| args.get(i).and_then(|v| v.as_f64());
            let flag = args.first().and_then(|v| v.as_bool()).unwrap_or(true);
            match a {
                "setSize" | "setContentSize" => match (n(0), n(1)) {
                    (Some(wd), Some(ht)) => e(w.set_size(LogicalSize::new(wd, ht))),
                    _ => Err(err("setSize needs width, height", Some("EINVAL"))),
                },
                "setPosition" => match (n(0), n(1)) {
                    (Some(x), Some(y)) => e(w.set_position(LogicalPosition::new(x, y))),
                    _ => Err(err("setPosition needs x, y", Some("EINVAL"))),
                },
                "setBounds" => {
                    let b = args.first().cloned().unwrap_or(Value::Null);
                    let f = |k: &str| b.get(k).and_then(|v| v.as_f64());
                    if let (Some(x), Some(y)) = (f("x"), f("y")) {
                        e(w.set_position(LogicalPosition::new(x, y)))?;
                    }
                    if let (Some(wd), Some(ht)) = (f("width"), f("height")) {
                        e(w.set_size(LogicalSize::new(wd, ht)))?;
                    }
                    Ok(Value::Null)
                }
                "show" => e(w.show()),
                "hide" => e(w.hide()),
                "focus" => e(w.set_focus()),
                "minimize" => e(w.minimize()),
                "maximize" => e(w.maximize()),
                "unmaximize" => e(w.unmaximize()),
                "restore" => {
                    if w.is_minimized().unwrap_or(false) {
                        e(w.unminimize())?;
                    }
                    e(w.show())
                }
                // the same path as the user's close button (host -> close-requested -> app decides)
                "close" => e(w.close()),
                "destroy" => e(w.destroy()),
                "center" => e(w.center()),
                "setAlwaysOnTop" => e(w.set_always_on_top(flag)),
                "setFullScreen" => e(w.set_fullscreen(flag)),
                "setZoomFactor" => e(w.set_zoom(n(0).unwrap_or(1.0))),
                "bounds" => Ok(describe(w, wv2::zoom(w).await)),
                other => Err(err(format!("unknown window action {other}"), Some("EINVAL"))),
            }
        }
        _ => Err(err("unreachable", None)),
    }
}

#[cfg(windows)]
async fn mods_chart_capture_grab(w: &tauri::WebviewWindow) -> Result<(Vec<u8>, u32, u32), String> {
    let s = super::chart_capture::grab_window(w, None, false, true).await?;
    Ok((s.png, s.width, s.height))
}

// ---------------------------------------------------------------- server

fn random_token() -> String {
    let mut b = [0u8; 32];
    let _ = getrandom::getrandom(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Serves NDJSON connections until the process ends.
pub async fn serve(app: Option<AppHandle>, listener: tokio::net::TcpListener, token: String) {
    let token = Arc::new(token);
    loop {
        let Ok((sock, peer)) = listener.accept().await else { continue };
        if !peer.ip().is_loopback() {
            continue;
        }
        let (app, token) = (app.clone(), token.clone());
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
            let (rd, mut wr) = sock.into_split();
            let mut lines = tokio::io::BufReader::new(rd).lines();
            let first = match tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line()).await {
                Ok(Ok(Some(l))) => l,
                _ => return,
            };
            if !check_auth(&first, &token) {
                let _ = wr.write_all(b"{\"error\":\"auth\"}\n").await;
                return;
            }
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let mut events = bus().subscribe();
            let _ = tx.send(json!({"hello": true, "version": env!("CARGO_PKG_VERSION")}).to_string());
            let etx = tx.clone();
            let ev_task = tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(ev) => {
                            if etx.send(ev.to_string()).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            let _ = etx.send(json!({"event":"lagged","count":n}).to_string());
                        }
                        Err(_) => break,
                    }
                }
            });
            let writer = tokio::spawn(async move {
                while let Some(mut l) = rx.recv().await {
                    l.push('\n');
                    if wr.write_all(l.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                let (app, tx) = (app.clone(), tx.clone());
                tokio::spawn(async move {
                    let out = match serde_json::from_str::<Value>(&line) {
                        Ok(req) => {
                            let id = req.get("id").cloned().unwrap_or(Value::Null);
                            match handle(app.as_ref(), &req).await {
                                Ok(v) => json!({"id": id, "ok": true, "value": v}),
                                Err(e) => json!({"id": id, "ok": false, "error": e}),
                            }
                        }
                        Err(e) => json!({"id": null, "ok": false, "error": err(format!("bad json: {e}"), Some("EINVAL"))}),
                    };
                    let _ = tx.send(out.to_string());
                });
            }
            ev_task.abort();
            drop(tx);
            let _ = writer.await;
        });
    }
}

/// Window watcher: attaches new windows and pushes the window list when it changes.
fn watch(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        use tauri::Manager as _;
        let mut last = Value::Null;
        let mut tick = 0u64;
        loop {
            let wins = app.webview_windows();
            for (label, w) in &wins {
                let fresh = {
                    let mut s = states().lock().unwrap();
                    if s.contains_key(label) {
                        false
                    } else {
                        s.insert(label.clone(), WinState { loading: false, zoom: 1.0 });
                        true
                    }
                };
                if fresh {
                    #[cfg(windows)]
                    wv2::attach(w);
                }
                #[cfg(windows)]
                if fresh || tick % 10 == 0 {
                    let z = wv2::zoom(w).await;
                    if let Some(s) = states().lock().unwrap().get_mut(label) {
                        s.zoom = z;
                    }
                }
            }
            states().lock().unwrap().retain(|l, _| wins.contains_key(l));
            let list = list_windows(Some(&app));
            if list != last {
                push(json!({"event": "windows", "list": list}));
                last = list;
            }
            tick += 1;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
}

fn start(app: AppHandle, port: u16) {
    let token = std::env::var("PENNY_DEV_TOKEN").ok().filter(|t| t.len() >= 16);
    let printed = token.is_none();
    let token = token.unwrap_or_else(random_token);
    tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(e) => {
                crate::host::log(&format!("dev-control: cannot listen on 127.0.0.1:{port}: {e}"));
                println!("PENNY_DEV_CONTROL {}", json!({"error": e.to_string()}));
                return;
            }
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        let line = if printed { json!({"port": port, "token": token}) } else { json!({"port": port}) };
        {
            use std::io::Write as _;
            let mut o = std::io::stdout().lock();
            let _ = writeln!(o, "PENNY_DEV_CONTROL {line}");
            let _ = o.flush();
        }
        crate::host::log(&format!("dev-control listening on 127.0.0.1:{port} (verify={:?})", verify_name()));
        watch(app.clone());
        serve(Some(app), listener, token).await;
    });
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if let (Some(app), Some(port)) = (&ctx.app, requested_port()) {
        start(app.clone(), port);
        // dev-only: main.cjs answered true for --verify*/--smoke*/--probe*; a dev-control verify run is the same
        // (no first-run walkthrough / tour). Registered only with --dev-control so a normal run is untouched.
        r.on_sync("app:test-mode", |_c| async_free_test_mode());
    }
    if harness_test(ctx) {
        r.handle("__test:devctl", |c| async move {
            let req = crate::ipc::unwrap(c.args.first().cloned().unwrap_or(Value::Null));
            Ok(match handle(None, &req).await {
                Ok(v) => json!({"ok": true, "value": v}),
                Err(e) => json!({"ok": false, "error": e}),
            })
        });
        r.handle("__test:devctl-listen", |c| async move {
            let token = c.args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
            let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| err(e.to_string(), None))?;
            let port = l.local_addr().map_err(|e| err(e.to_string(), None))?.port();
            tokio::spawn(serve(None, l, token));
            Ok(json!(port))
        });
        r.handle("__test:devctl-emit", |c| async move {
            push(crate::ipc::unwrap(c.args.first().cloned().unwrap_or(Value::Null)));
            Ok(Value::Null)
        });
        r.handle("__test:devctl-auth", |c| async move {
            let line = c.args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
            let token = c.args.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
            Ok(json!(check_auth(&line, &token)))
        });
    }
}

fn async_free_test_mode() -> crate::ipc::Res {
    Ok(json!(test_mode()))
}
