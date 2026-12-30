// Penny Chart Rust host, stage 0: Tauri windows + Node sidecar running main.cjs. Contract: rust-host/STAGE0-PROTOCOL.md.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod boot;
mod host;
mod import_ui;
mod ipc;
mod jsutil;
mod mods;
mod ops;
mod profile_import;
mod safe_storage;
mod wins;
#[cfg(windows)]
mod win32;

use host::{log, norm_error, Host};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::Arc;
use tauri::http::{Response, StatusCode};
use tauri::{Manager, RunEvent, State, WebviewWindow};

type HostState<'a> = State<'a, Arc<Host>>;

/// Answer for a sendSync request (`pennysync` scheme).
/// 200 + encoded value; 500 + JSON `{message,code?}` on error. Empty body = no arguments (`[]`).
pub fn sync_response(h: &Arc<Host>, win: u64, raw_ch: &str, body: &[u8]) -> Response<Cow<'static, [u8]>> {
    let tr = ipc::trace_on().then(|| (ipc::epoch_ms(), std::time::Instant::now()));
    let ch = percent_encoding::percent_decode_str(raw_ch).decode_utf8_lossy().to_string();
    let args = if body.is_empty() { "[]".to_string() } else { String::from_utf8_lossy(body).to_string() };
    let routed = h.router.sync(&h.ctx, win, &ch, &args);
    let (status, out) = match routed.unwrap_or_else(|| h.request_blocking(win, &ch, args)) {
        Ok(v) => (StatusCode::OK, v),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Some((at, t0)) = tr {
        log(&format!("[ipctrace] sync {ch} at={at:.2} wait=0 first=0 total={}", t0.elapsed().as_micros()));
    }
    cors(Response::builder().status(status).header("Content-Type", "text/plain; charset=utf-8"))
        .body(Cow::Owned(out.into_bytes()))
        .unwrap()
}

/// Origin of the app's own pages (WebView2 serves the `tauri` scheme there). A page of another origin shown in an app webview
/// (social login, a local iframe) must not reach sendSync: in Electron only a window with the preload could. Browsers always
/// send Origin on these cross-origin POSTs and a page cannot drop it.
const APP_ORIGIN: &str = "http://tauri.localhost";

fn foreign_origin(h: &tauri::http::HeaderMap) -> bool {
    h.get("Origin").is_some_and(|o| o.as_bytes() != APP_ORIGIN.as_bytes())
}

fn cors(b: tauri::http::response::Builder) -> tauri::http::response::Builder {
    b.header("Access-Control-Allow-Origin", APP_ORIGIN)
        .header("Access-Control-Allow-Headers", "*")
        .header("Access-Control-Allow-Methods", "POST, GET, OPTIONS")
        .header("Cache-Control", "no-store")
}

#[tauri::command]
async fn penny_invoke(window: WebviewWindow, host: HostState<'_>, ch: String, args: Option<String>) -> Result<tauri::ipc::Response, Value> {
    let win = wins::win_id(window.label());
    let args = args.unwrap_or_else(|| "[]".into());
    // the reply text is JSON: given as the response body, the page parses it once (a String result would be sent as a
    // JSON string and parsed twice)
    let r = match host.router.invoke(&host.ctx, win, &ch, &args).await {
        Some(r) => r,
        None => host.request("invoke", win, &ch, args).await,
    };
    r.map(tauri::ipc::Response::new)
}

#[tauri::command]
async fn penny_send(window: WebviewWindow, host: HostState<'_>, ch: String, args: Option<String>) -> Result<(), Value> {
    let win = wins::win_id(window.label());
    let args = args.unwrap_or_else(|| "[]".into());
    if host.router.send(&host.ctx, win, &ch, &args) {
        return Ok(());
    }
    if !host.has_sidecar() {
        host::no_handler(&ch);
        return Ok(());
    }
    host.send(json!({"t":"send","win":win,"ch":ch,"args":args}));
    Ok(())
}

#[tauri::command]
async fn penny_eval_result(host: HostState<'_>, id: u64, ok: bool, value: Option<Value>, error: Option<Value>) -> Result<(), Value> {
    let w = host.evals.lock().unwrap().remove(&id);
    if let Some(w) = w {
        let r = if ok {
            Ok(match value {
                Some(Value::String(s)) => s,
                None | Some(Value::Null) => "{\"$x\":1}".into(),
                Some(v) => v.to_string(),
            })
        } else {
            Err(norm_error(error))
        };
        let _ = w.tx.send(r);
    }
    Ok(())
}

/// Caption buttons and drag from the shim: minimize, toggleMaximize, close (= user close), startDrag;
/// also maximize, unmaximize, isMaximized.
#[tauri::command]
async fn penny_win(window: WebviewWindow, host: HostState<'_>, op: String, width: Option<f64>, height: Option<f64>, popup: Option<String>) -> Result<Value, Value> {
    // WebView2 hands the calls of a `window.open('')` pop-up (about:blank) to its opener: the pop-up names itself, or its
    // title bar would move the main window
    let window = match popup.filter(|l| mods::options_popup::is_popup_of(wins::win_id(window.label()), wins::win_id(l))) {
        Some(l) => window.app_handle().get_webview_window(&l).unwrap_or(window),
        None => window,
    };
    let e = |r: tauri::Result<()>| r.map_err(|x| json!({"message": x.to_string()}));
    match op.as_str() {
        "minimize" => e(window.minimize())?,
        "maximize" => e(window.maximize())?,
        "unmaximize" => e(window.unmaximize())?,
        "toggleMaximize" => {
            if window.is_maximized().unwrap_or(false) {
                e(window.unmaximize())?
            } else {
                e(window.maximize())?
            }
        }
        "close" => {
            // background close dialog first (only once background::start ran), then host-owned close guards /
            // sidecar `close-requested` (wins::request_close).
            let id = wins::win_id(window.label());
            if !mods::background::on_close_requested(id) {
                wins::request_close(&host, id)
            }
        }
        "startDrag" => e(window.start_dragging())?,
        // window.resizeTo (WebView2 ignores it in an app window): outer size, like the DOM call
        "resizeTo" => wins::set_bounds(&window, None, None, width.filter(|v| v.is_finite()), height.filter(|v| v.is_finite()))?,
        "isMaximized" => return Ok(json!(window.is_maximized().unwrap_or(false))),
        _ => return Err(json!({"message": format!("unsupported penny_win op {op}")})),
    }
    Ok(Value::Null)
}

fn main() {
    // 4.0.16: the headless contract harness (and every PENNY_S10_TEST seam behind it) only in dev-control/debug builds
    if crate::mods::dev_control::ENABLED && std::env::args().any(|a| a == "--ipc-harness") {
        // contract tests: the first-run Electron profile import, only when PENNY_IMPORT_FROM asks for it
        if std::env::var_os("PENNY_IMPORT_FROM").is_some() {
            host::init_log();
            profile_import::run_if_needed();
        }
        ipc::run_harness();
        return;
    }
    // stage 10.5: Claude / Codex / OpenCode start the MCP relay as `penny-chart-rust.exe --mcp-server` (stdio JSON-RPC to the
    // running app). Before Tauri and single-instance: this process never opens a window.
    if std::env::args().any(|a| a == "--mcp-server") {
        std::process::exit(mods::mcp_server::run_mcp_server(std::env::args().collect()));
    }
    // credential-policy wipe when security asks for it (JS: security.cjs -> require('./credential-policy.cjs').wipe(root))
    mods::security::set_wipe_hook(|root| {
        if let Err(e) = mods::credential_policy::wipe(root) {
            log(&format!("credential wipe: {e}"));
        }
    });
    host::init_log();
    host::log_panics();
    #[cfg(windows)]
    if let Ok(pid) = std::env::var("PENNY_RELAUNCH_WAIT") {
        if let Ok(pid) = pid.parse() {
            win32::wait_pid(pid, 15_000);
        }
        std::env::remove_var("PENNY_RELAUNCH_WAIT");
    }
    // first run of the Rust edition on a PC with an Electron Penny Chart profile: copy it over before anything reads or
    // writes userData (bundle files, history location, the router, windows). May ask, or end the process (profile_import.rs).
    profile_import::run_if_needed();
    // stage 10.7: Node-free boot (boot.rs) only when asked; the default still runs main.cjs in the sidecar.
    let native = boot::native();
    if native {
        boot::pre_tauri();
    }

    // dev-control (verify runs) skips the single-instance lock, as main.cjs did in test mode: a running dev app must
    // not swallow the test launch.
    let builder = tauri::Builder::default();
    let builder = if mods::dev_control::requested_port().is_none() {
        builder.plugin(tauri_plugin_single_instance::init(move |app, argv, cwd| {
            if native {
                mods::background::open();
            } else if let Some(h) = host::host(app) {
                h.app_event("second-instance", json!({"argv": argv, "cwd": cwd}));
            }
        }))
    } else {
        builder
    };
    let app = builder
        .plugin(mods::page_ui::keep_native_dialogs()) // before the dialog plugin
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![penny_invoke, penny_send, penny_eval_result, penny_win])
        // sendSync: synchronous XHR POST http://pennysync.localhost/<ch>, header X-Penny-Win.
        // Answered from a tokio task: the main thread never blocks.
        .register_asynchronous_uri_scheme_protocol("pennysync", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            let label = ctx.webview_label().to_string();
            if ipc::trace_on() {
                log(&format!("[ipctrace] syncreq {} at={:.2}", req.uri().path(), ipc::epoch_ms()));
            }
            if foreign_origin(req.headers()) {
                log(&format!("[sync] refused: {} from another origin", req.uri().path()));
                responder.respond(Response::builder().status(403).body(Vec::new()).unwrap());
                return;
            }
            tauri::async_runtime::spawn_blocking(move || {
                if req.method() == tauri::http::Method::OPTIONS {
                    responder.respond(cors(Response::builder().status(204)).body(Vec::new()).unwrap());
                    return;
                }
                let Some(h) = host::host(&app) else {
                    responder.respond(Response::builder().status(503).body(b"host not ready".to_vec()).unwrap());
                    return;
                };
                let mut win = wins::win_id(&label);
                if win == 0 {
                    win = req.headers().get("X-Penny-Win").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok()).unwrap_or(0);
                }
                let r = sync_response(&h, win, req.uri().path().trim_start_matches('/'), req.body());
                let (parts, body) = r.into_parts();
                responder.respond(Response::from_parts(parts, body.into_owned()));
            });
        })
        // stage 10 ext: module install files (`modules.cjs` protocol `penny-module`), served by mods::modules
        .register_uri_scheme_protocol("penny-module", |ctx, req| mods::modules::handle_scheme(ctx.app_handle(), &req))
        // add-on panels (docs/ADDONS.md), one site per add-on, served by mods::addons
        .register_uri_scheme_protocol("penny-addon", |_ctx, req| mods::addons::handle_scheme(&req))
        .setup(move |app| {
            if native {
                if let Err(e) = boot::setup(app.handle()) {
                    log(&format!("native boot: {e}"));
                    std::process::exit(0);
                }
                #[cfg(windows)]
                std::thread::spawn(host::shortcut::repair);
                return Ok(());
            }
            match Host::start(app.handle().clone()) {
                Ok(h) => {
                    app.manage(h);
                }
                Err(e) => {
                    log(&e);
                    let _ = tauri_plugin_dialog::DialogExt::dialog(app.handle())
                        .message(format!("Penny Chart could not start its Node sidecar.\n\n{e}"))
                        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                        .blocking_show();
                    std::process::exit(1);
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // Window and webview events run on the main thread, outside the async runtime. The ported modules call `tokio::spawn`
    // from their close/hide handlers, which panics there (= the whole app ends, panic="abort"): keep the runtime entered.
    let rt = tauri::async_runtime::handle();
    let _rt = rt.inner().enter();
    app.run(move |app, ev| match ev {
        // the sidecar decides when to quit (Electron's window-all-closed); a plain "no windows left" does not exit.
        // Native boot: main.cjs `window-all-closed` -> `if(!keepAlive()) quit()` (quit() ends with app.exit(code)).
        RunEvent::ExitRequested { code: None, api, .. } => {
            api.prevent_exit();
            if native && !mods::background::keep_alive() {
                mods::background::quit();
            }
        }
        RunEvent::Exit => {
            if let Some(h) = host::host(app) {
                if native {
                    // exits that did not go through background::quit() (dev-control quit, app.exit) still run the quit order,
                    // without the window-state question to the pages: this is the main thread, they could not answer
                    mods::background::exiting();
                    tauri::async_runtime::block_on(mods::background::quit_sequence(&h.ctx));
                    mods::takeover::remove_marker(&h.ctx.user_data);
                    mods::vault::lock_now(); // vault.cjs will-quit
                }
                h.shutdown();
            }
            #[cfg(windows)]
            if ops::RELAUNCH.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe)
                        .args(std::env::args().skip(1))
                        .env("PENNY_RELAUNCH_WAIT", std::process::id().to_string())
                        .spawn();
                }
            }
        }
        _ => {}
    });
}
