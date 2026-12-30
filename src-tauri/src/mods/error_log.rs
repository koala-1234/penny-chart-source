//! Port of `error-log.cjs` glue (+ the `gpu-safe.cjs` flag file) on top of `penny_core::error_log`:
//! `errors:record` (send), `errors:list|clear|copy|show`, `gpu:safe`, `gpu:setSafe`, event `errors:changed`.
//! `record()` is the entry point for host-side errors (other Rust modules call it).
//! Differences: the report's "Electron {electron}" slot carries the WebView2 version; no GPU feature status line
//! (WebView2 has no getGPUFeatureStatus); every bridged window counts as "ours" (the host serves only app pages).
use super::main_locale::{l, t};
use crate::ipc::{Ctx, Router};
use penny_core::error_log::{clean, Entry, ErrorLog, Recorded};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

struct State {
    log: Mutex<ErrorLog>,
    file: PathBuf,
    gen: AtomicU64,
    ctx: Arc<Ctx>,
}
static STATE: OnceLock<Arc<State>> = OnceLock::new();

fn home() -> String {
    std::env::var("USERPROFILE").unwrap_or_default()
}

// ---- gpu-safe.cjs: %APPDATA%\penny-chart-gpu-safe.json, read before any window exists ----
fn gpu_file() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default().join("penny-chart-gpu-safe.json")
}
pub fn gpu_on() -> bool {
    let v: Value = std::fs::read_to_string(gpu_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    let on = match v.get("on") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    };
    on || std::env::args().any(|a| a == "--gpu-safe")
}
pub fn gpu_set(value: bool, reason: &str) {
    gpu_set_by(value, reason, false)
}
/// 4.0.10: `manual` (옵션 › 그래픽 호환 모드) is kept as set; an automatic one is tried again later ([`gpu_expire`]).
pub fn gpu_set_by(value: bool, reason: &str, manual: bool) {
    if value {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        let body = json!({"on": true, "reason": crate::jsutil::slice16(reason, 200), "at": now, "manual": manual, "version": env!("CARGO_PKG_VERSION")});
        let _ = std::fs::write(gpu_file(), body.to_string());
    } else {
        let _ = std::fs::remove_file(gpu_file());
    }
}
fn gpu_doc() -> Value {
    std::fs::read_to_string(gpu_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}
fn gpu_retry_file() -> PathBuf {
    gpu_file().with_file_name("penny-chart-gpu-safe.retried.json")
}
/// 4.0.10: compatibility mode turned on automatically (a window that would not load, or an older app's "GPU crashed") stayed on
/// for good, and the charts ran without the GPU (drag and wheel at ~45 instead of 165 frames/s). It is tried again once the app
/// was updated since, or 3 days later; if the GPU fails again, safe_load turns it back on. Set in Options: kept.
/// Before the first window (boot.rs). The switched-off record is kept in `penny-chart-gpu-safe.retried.json` for Options.
pub fn gpu_expire() -> Option<Value> {
    // test runs share %APPDATA% with the real app: leave its file alone (PENNY_GPU_EXPIRE_TEST: a test with its own APPDATA)
    if std::env::args().any(|a| a == "--gpu-safe") || (super::dev_control::test_mode() && std::env::var_os("PENNY_GPU_EXPIRE_TEST").is_none()) {
        return None;
    }
    let v = gpu_doc();
    if v.get("on").is_none_or(|o| matches!(o, Value::Bool(false) | Value::Null)) {
        return None;
    }
    let reason = v.get("reason").and_then(|r| r.as_str()).unwrap_or("");
    let manual = v.get("manual") == Some(&json!(true)) || ["옵션에서 직접", "Set manually in Options"].contains(&reason);
    if manual {
        return None;
    }
    let at = v.get("at").and_then(|a| a.as_f64()).unwrap_or(0.0);
    let updated = v.get("version").and_then(|x| x.as_str()) != Some(env!("CARGO_PKG_VERSION"));
    if !updated && now_ms() - at < 3.0 * 86_400_000.0 {
        return None;
    }
    let mut record = v.clone();
    record["retriedAt"] = json!(now_ms() as u64);
    let _ = std::fs::write(gpu_retry_file(), record.to_string());
    let _ = std::fs::remove_file(gpu_file());
    Some(record)
}
/// Decided once at start (main.rs applies it to WebView2 before the first window).
pub static GPU_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

fn local_time(ms: f64) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(ms as i64) else { return String::new() };
    ts.to_zoned(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S").to_string()
}

fn notify_changed(st: &State) {
    st.ctx.emit_all("errors:changed", vec![]);
}

fn save_later(st: &Arc<State>) {
    let g = st.gen.fetch_add(1, Ordering::SeqCst) + 1;
    let st = st.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if st.gen.load(Ordering::SeqCst) == g {
            st.log.lock().unwrap().flush();
        }
    });
}

/// `record({source, kind, message, stack, page})`
pub fn record(source: &str, kind: &str, message: &str, stack: &str, page: &str) {
    let Some(st) = STATE.get() else { return };
    let r = st.log.lock().unwrap().record(&Entry {
        source,
        source_raw: Some(source),
        kind,
        message,
        stack,
        page,
        version: &st.ctx.version,
        now: now_ms(),
    });
    if r == Recorded::Nothing {
        return;
    }
    save_later(st);
    if r == Recorded::Added {
        notify_changed(st);
    }
}

/// From the panic hook: recorded and written at once (the process is about to end), never waiting for a lock.
pub fn record_panic(message: &str) {
    let Some(st) = STATE.get() else { return };
    let Ok(mut log) = st.log.try_lock() else { return };
    log.record(&Entry {
        source: "main",
        source_raw: Some("main"),
        kind: "crash",
        message,
        stack: "",
        page: "",
        version: &st.ctx.version,
        now: now_ms(),
    });
    log.flush();
}

fn os_release() -> String {
    #[cfg(windows)]
    {
        // RtlGetVersion is not affected by the manifest-based version lie
        #[repr(C)]
        struct Osv {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform: u32,
            csd: [u16; 128],
        }
        #[link(name = "ntdll")]
        extern "system" {
            fn RtlGetVersion(v: *mut Osv) -> i32;
        }
        let mut v = Osv { size: std::mem::size_of::<Osv>() as u32, major: 0, minor: 0, build: 0, platform: 0, csd: [0; 128] };
        if unsafe { RtlGetVersion(&mut v) } == 0 {
            return format!("{}.{}.{}", v.major, v.minor, v.build);
        }
    }
    String::new()
}

fn total_mem_gb() -> u64 {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Mem {
            len: u32,
            load: u32,
            total: u64,
            avail: u64,
            total_page: u64,
            avail_page: u64,
            total_virt: u64,
            avail_virt: u64,
            ext: u64,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalMemoryStatusEx(m: *mut Mem) -> i32;
        }
        let mut m = Mem { len: std::mem::size_of::<Mem>() as u32, load: 0, total: 0, avail: 0, total_page: 0, avail_page: 0, total_virt: 0, avail_virt: 0, ext: 0 };
        if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 {
            return (m.total as f64 / (1u64 << 30) as f64).round() as u64;
        }
    }
    0
}

fn gpu_line() -> String {
    let active = GPU_ACTIVE.load(Ordering::SeqCst);
    t(
        "en103.main.errlog.gfx",
        &[
            ("state", if active { l("en103.main.errlog.gfxCompat") } else { l("en103.main.errlog.gfxOn") }),
            ("next", if gpu_on() && !active { l("en103.main.errlog.gfxNext") } else { String::new() }),
            ("status", String::new()),
        ],
    )
}

pub fn report() -> String {
    let Some(st) = STATE.get() else { return String::new() };
    let mut log = st.log.lock().unwrap();
    let wv = tauri::webview_version().unwrap_or_default();
    let exe_dir = crate::ipc::exe_dir().to_string_lossy().into_owned();
    let head = vec![
        t("en103.main.errlog.title", &[("version", st.ctx.version.clone())]),
        t("en103.main.errlog.written", &[("time", local_time(now_ms()))]),
        t("en103.main.errlog.sys", &[("release", os_release()), ("arch", "x64".into()), ("electron", wv), ("mem", total_mem_gb().to_string())]),
        t("en103.main.errlog.install", &[("path", clean(&exe_dir, &home()))]),
        gpu_line(),
        t("en103.main.errlog.count", &[("n", log.len().to_string())]),
    ];
    let times: Vec<String> = log.report_times().into_iter().map(local_time).collect();
    log.report(&head, &times, &l("en103.main.errlog.times"), &l("en103.main.errlog.page"), &l("en103.main.errlog.none"))
}

fn ok(data: Value) -> Result<Value, Value> {
    Ok(json!({"ok": true, "data": data}))
}

/// `(senderFrame.url.split('/renderer/')[1]||'').split('?')[0]`: the page file of the calling window.
pub fn page_of(ctx: &Ctx, win: u64) -> String {
    use tauri::Manager as _;
    let Some(w) = ctx.app.as_ref().and_then(|a| a.get_webview_window(&crate::wins::label(win))) else { return String::new() };
    let Ok(u) = w.url() else { return String::new() };
    u.path().trim_start_matches('/').to_string()
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let file = ctx.user_data.join("error-log.json");
    let st = Arc::new(State { log: Mutex::new(ErrorLog::new(file.clone(), home())), file, gen: AtomicU64::new(0), ctx: ctx.clone() });
    let _ = STATE.set(st);
    GPU_ACTIVE.store(gpu_on(), Ordering::SeqCst);

    r.on("errors:record", |c| async move {
        let p = c.arg(0);
        if !p.is_object() {
            return Ok(Value::Null);
        }
        let s = |k: &str, d: &str| match p.get(k) {
            None | Some(Value::Null) => d.to_string(),
            Some(v) if crate::ipc::is_undef(v) => d.to_string(),
            Some(v) => {
                let x = crate::jsutil::js_string(v);
                // String(p.kind||'error'): falsy values fall back
                if x.is_empty() || matches!(v, Value::Bool(false)) || v.as_f64() == Some(0.0) {
                    d.to_string()
                } else {
                    x
                }
            }
        };
        record("window", &s("kind", "error"), &s("message", ""), &s("stack", ""), &page_of(&c.ctx, c.win));
        Ok(Value::Null)
    });
    // sidecar stub rust-host/hosted/error-log.cjs: main-process records with their own source/kind/page
    r.handle("__host:error-record", |c| async move {
        let p = c.arg(0);
        let s = |k: &str, d: &str| p.get(k).and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| d.to_string());
        record(&s("source", "app"), &s("kind", "error"), &s("message", ""), &s("stack", ""), &s("page", ""));
        Ok(Value::Null)
    });
    r.handle("errors:list", |_c| async move {
        let st = STATE.get().unwrap();
        let text = st.log.lock().unwrap().list_reversed();
        ok(serde_json::from_str(&text).unwrap_or(json!([])))
    });
    r.handle("errors:clear", |_c| async move {
        let st = STATE.get().unwrap();
        st.log.lock().unwrap().clear();
        save_later(st);
        notify_changed(st);
        ok(json!(true))
    });
    r.handle("errors:copy", |c| async move {
        let text = report();
        if let Some(app) = &c.ctx.app {
            use tauri_plugin_clipboard_manager::ClipboardExt as _;
            let _ = app.clipboard().write_text(text.clone());
        }
        ok(json!({"length": crate::jsutil::len16(&text)}))
    });
    r.handle("gpu:safe", |_c| async move {
        let doc = gpu_doc();
        let active = GPU_ACTIVE.load(Ordering::SeqCst);
        let retried: Value = std::fs::read_to_string(gpu_retry_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        ok(json!({"active": active, "next": gpu_on(), "reason": doc.get("reason"), "at": doc.get("at"), "manual": doc.get("manual"),
            "retried": if active { Value::Null } else { retried }}))
    });
    r.handle("gpu:setSafe", |c| async move {
        let v = c.arg(0);
        let on = !matches!(v, Value::Null | Value::Bool(false)) && v.as_f64() != Some(0.0) && v.as_str() != Some("");
        gpu_set_by(on, &l("en103.main.errlog.manual"), true);
        let _ = std::fs::remove_file(gpu_retry_file());
        if on != GPU_ACTIVE.load(Ordering::SeqCst) {
            if c.ctx.app.is_some() {
                tauri::async_runtime::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    super::background::restart();
                });
            }
        }
        ok(json!(true))
    });
    r.handle("errors:show", |c| async move {
        let st = STATE.get().unwrap();
        if !st.file.exists() {
            let text = st.log.lock().unwrap().json();
            let _ = std::fs::write(&st.file, text);
        }
        if let Some(app) = &c.ctx.app {
            use tauri_plugin_opener::OpenerExt as _;
            let _ = app.opener().reveal_item_in_dir(&st.file);
        }
        ok(json!(true))
    });
}
