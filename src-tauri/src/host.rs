// Shared host state + the Node sidecar process (NDJSON over stdio). See rust-host/STAGE0-PROTOCOL.md.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// Callback that receives a sidecar `reply` message (whole JSON object).
type ReplyFn = Box<dyn FnOnce(Value) + Send>;

#[derive(Default, Clone)]
pub struct WinInfo {
    pub loaded_once: bool,
    /// between the start and the end of a page load
    pub loading: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub fullscreen: bool,
}

pub struct EvalWait {
    pub label: String,
    pub tx: oneshot::Sender<Result<String, Value>>,
}

pub struct Host {
    pub app: AppHandle,
    pub root: PathBuf,
    tx: mpsc::UnboundedSender<String>,
    ready: Mutex<(bool, Vec<String>)>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, ReplyFn>>,
    pub next_eval: AtomicU64,
    pub evals: Mutex<HashMap<u64, EvalWait>>,
    pub wins: Mutex<HashMap<String, WinInfo>>,
    pub quitting: AtomicBool,
    calls: mpsc::UnboundedSender<Value>,
    pub ctx: Arc<crate::ipc::Ctx>,
    pub router: Arc<crate::ipc::Router>,
    /// false in the Node-free boot (`boot.rs`, PENNY_NATIVE_BOOT=1 / --native-boot): nothing is sent anywhere and
    /// requests for channels without a Rust handler fail at once with ENOHANDLER.
    sidecar: bool,
}

static LOG_FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn log(msg: &str) {
    err_line(&format!("[host] {msg}"));
    if let Ok(mut g) = LOG_FILE.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "[host] {msg}");
        }
    }
}

/// The release build aborts on a panic, which left no trace for the user: write it to the host log and to the error list
/// (option > info > error log) first. Locks are only tried, the panicking thread may hold them.
pub fn log_panics() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info.to_string();
        err_line(&format!("[host] panic: {text}"));
        if let Ok(mut g) = LOG_FILE.try_lock() {
            if let Some(f) = g.as_mut() {
                let _ = writeln!(f, "[host] panic: {text}");
            }
        }
        crate::mods::error_log::record_panic(&text);
        before(info);
    }));
}

fn log_raw(line: &str) {
    err_line(line);
    if let Ok(mut g) = LOG_FILE.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "{line}");
        }
    }
}

static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn uptime_ms() -> u128 {
    START.get_or_init(std::time::Instant::now).elapsed().as_millis()
}

/// `PENNY_UI_PROBE` set (diagnostics only): for the first 15 s a thread asks the main (UI) thread for a no-op every 2 ms and
/// logs each answer slower than 4 ms (`at` = epoch ms when asked).
pub fn ui_probe(app: &AppHandle) {
    if std::env::var_os("PENNY_UI_PROBE").is_none() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let end = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < end {
            let at = crate::ipc::epoch_ms();
            let t0 = std::time::Instant::now();
            let (tx, rx) = std::sync::mpsc::channel();
            if app.run_on_main_thread(move || { let _ = tx.send(()); }).is_err() {
                break;
            }
            let _ = rx.recv_timeout(Duration::from_secs(3));
            let d = t0.elapsed().as_secs_f64() * 1000.0;
            if d > 4.0 {
                log(&format!("[uiprobe] at={at:.1} lat={d:.1}"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
}

pub fn init_log() {
    uptime_ms();
    if let Ok(p) = std::env::var("PENNY_HOST_LOG") {
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            *LOG_FILE.lock().unwrap() = Some(f);
        }
    }
}

pub fn app_root() -> PathBuf {
    if let Ok(r) = std::env::var("PENNY_APP_ROOT") {
        if !r.is_empty() {
            return PathBuf::from(r);
        }
    }
    // installed build: the packer (rust-host/stage-pack.cjs) puts the app files in <exe dir>/app
    if let Some(bundled) = bundled_app() {
        return bundled;
    }
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    p.canonicalize().map(strip_verbatim).unwrap_or(p)
}

fn bundled_app() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.join("app");
    // Node build: main.cjs is there; Node-free build (rust-host/stage-pack-nonode.cjs): the `.penny-app` marker
    (dir.join("main.cjs").is_file() || dir.join(".penny-app").is_file()).then_some(dir)
}

/// node.exe for the sidecar: PENNY_NODE, else the one shipped in the installed app folder, else `node` on PATH.
fn node_exe() -> String {
    if let Some(n) = std::env::var("PENNY_NODE").ok().filter(|s| !s.is_empty()) {
        return n;
    }
    if let Some(n) = bundled_app().map(|d| d.join("node.exe")).filter(|n| n.is_file()) {
        return n.to_string_lossy().into_owned();
    }
    "node".into()
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy().to_string();
    match s.strip_prefix(r"\\?\") {
        Some(r) => PathBuf::from(r),
        None => p,
    }
}

impl Host {
    /// Spawns the sidecar and returns the shared host. Must be called inside the Tauri runtime (setup).
    pub fn start(app: AppHandle) -> Result<Arc<Host>, String> {
        let root = app_root();
        let script = std::env::var("PENNY_SIDECAR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("rust-host").join("sidecar.cjs"));
        let node = node_exe();
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        log(&format!("root={} sidecar={} node={}", root.display(), script.display(), node));

        let mut cmd = tokio::process::Command::new(&node);
        cmd.arg(&script)
            // host argv after the script (like Electron's process.argv tail)
            .args(std::env::args().skip(1))
            .current_dir(&root)
            .env("PENNY_APP_ROOT", &root)
            // installed build: the sidecar reports app.isPackaged = true (resources, icons, no dev tools) like Electron
            .env("PENNY_PACKAGED", if bundled_app().is_some() { "1" } else { "0" })
            .env("PENNY_HOST_EXE", &exe)
            .env("PENNY_HOST_VERSION", env!("CARGO_PKG_VERSION"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = cmd.spawn().map_err(|e| format!("cannot start sidecar ({node}): {e}"))?;
        #[cfg(windows)]
        if let Some(pid) = child.id() {
            crate::win32::kill_with_host(pid);
        }
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let (calls, mut calls_rx) = mpsc::unbounded_channel::<Value>();
        crate::mods::main_locale::init(&root, &crate::ipc::user_data_dir());
        let (ctx, router) = crate::ipc::build(Some(&app), root.clone());
        let host = Arc::new(Host {
            ctx,
            router,
            app: app.clone(),
            root,
            tx,
            ready: Mutex::new((false, Vec::new())),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            next_eval: AtomicU64::new(1),
            evals: Mutex::new(HashMap::new()),
            wins: Mutex::new(HashMap::new()),
            quitting: AtomicBool::new(false),
            calls,
            sidecar: true,
        });
        // calls run in arrival order (win.create must finish before the next call on that window);
        // slow ops (eval, dialogs, quit) are started in order but awaited in their own task
        let h = host.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(m) = calls_rx.recv().await {
                let op = m.get("op").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let slow = op == "win.eval" || op.starts_with("dialog.") || op.starts_with("app.") || op.starts_with("shell.");
                if slow {
                    let h2 = h.clone();
                    tauri::async_runtime::spawn(async move { h2.run_call(m).await });
                } else {
                    h.run_call(m).await;
                }
            }
        });

        // writer
        tauri::async_runtime::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });
        // stderr relay
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                log_raw(&format!("[sidecar] {l}"));
            }
        });
        // reader
        let h = host.clone();
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(l)) => {
                        if l.trim().is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(&l) {
                            Ok(m) => h.on_message(m),
                            Err(e) => log(&format!("bad sidecar line ({e}): {}", truncate(&l, 200))),
                        }
                    }
                    _ => break,
                }
            }
        });
        // exit watcher: the sidecar is the app; when it goes, the host goes (no restart in stage 0)
        let h = host.clone();
        tauri::async_runtime::spawn(async move {
            let status = child.wait().await;
            let code = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(1);
            log(&format!("sidecar exited ({status:?}); quitting"));
            let code = if h.quitting.load(Ordering::SeqCst) { 0 } else { code };
            h.app.exit(code);
            tokio::time::sleep(Duration::from_secs(3)).await;
            std::process::exit(code);
        });
        Ok(host)
    }

    /// Stage 10.7 Node-free boot: the shared host without a sidecar process. `ctx`/`router` are built by the caller
    /// (boot.rs prepares userData first). Messages for the sidecar are dropped; `request*` answer ENOHANDLER.
    pub fn start_native(app: AppHandle, root: PathBuf, ctx: Arc<crate::ipc::Ctx>, router: Arc<crate::ipc::Router>) -> Arc<Host> {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        drop(rx);
        let (calls, calls_rx) = mpsc::unbounded_channel::<Value>();
        drop(calls_rx);
        log(&format!("native boot: root={} (no sidecar)", root.display()));
        Arc::new(Host {
            ctx,
            router,
            app,
            root,
            tx,
            ready: Mutex::new((true, Vec::new())),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            next_eval: AtomicU64::new(1),
            evals: Mutex::new(HashMap::new()),
            wins: Mutex::new(HashMap::new()),
            quitting: AtomicBool::new(false),
            calls,
            sidecar: false,
        })
    }

    /// Stage 10: false once the build runs without the Node sidecar.
    pub fn has_sidecar(&self) -> bool {
        self.sidecar
    }

    fn write_now(&self, v: &Value) {
        let _ = self.tx.send(v.to_string());
    }

    /// Sends a message, queued until the sidecar said `ready`.
    pub fn send(&self, v: Value) {
        let mut g = self.ready.lock().unwrap();
        if g.0 {
            drop(g);
            self.write_now(&v);
        } else {
            g.1.push(v.to_string());
        }
    }

    fn on_message(self: &Arc<Self>, m: Value) {
        match m.get("t").and_then(|t| t.as_str()).unwrap_or("") {
            "ready" => {
                let queued = {
                    let mut g = self.ready.lock().unwrap();
                    g.0 = true;
                    std::mem::take(&mut g.1)
                };
                log(&format!("sidecar ready ({} queued)", queued.len()));
                for q in queued {
                    let _ = self.tx.send(q);
                }
            }
            "reply" => {
                let id = m.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let cb = self.pending.lock().unwrap().remove(&id);
                match cb {
                    Some(cb) => cb(m),
                    None => log(&format!("reply for unknown id {id}")),
                }
            }
            "call" => {
                let _ = self.calls.send(m);
            }
            "log" => {
                let level = m.get("level").and_then(|v| v.as_str()).unwrap_or("info");
                let msg = m.get("msg").map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
                log_raw(&format!("[sidecar:{level}] {msg}"));
            }
            other => log(&format!("unknown sidecar message t={other}")),
        }
    }

    async fn run_call(self: &Arc<Self>, m: Value) {
        let id = m.get("id").cloned().unwrap_or(Value::Null);
        let op = m.get("op").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let a = m.get("a").cloned().unwrap_or_else(|| json!({}));
        let res = crate::ops::dispatch(self, &op, a).await;
        let ok = res.is_ok();
        if let Err(e) = &res {
            if std::env::var("PENNY_HOST_DEBUG").is_ok() {
                log(&format!("call {op} failed: {e}"));
            }
        }
        let msg = match res {
            Ok(value) => json!({"t":"reply","id":id,"ok":true,"value":value}),
            Err(error) => json!({"t":"reply","id":id,"ok":false,"error":error}),
        };
        self.write_now(&msg);
        if ok {
            crate::ops::after_reply(self, &op).await;
        }
    }

    fn register(&self, cb: ReplyFn) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.pending.lock().unwrap().insert(id, cb);
        id
    }

    /// `invoke`/`sync`: request with a reply. Resolves to the encoded value string or the error object.
    pub async fn request(&self, t: &str, win: u64, ch: &str, args: String) -> Result<String, Value> {
        if !self.sidecar {
            return Err(no_handler(ch));
        }
        let (tx, rx) = oneshot::channel();
        let id = self.register(Box::new(move |m| {
            let _ = tx.send(m);
        }));
        self.send(json!({"t":t,"id":id,"win":win,"ch":ch,"args":args}));
        match rx.await {
            Ok(m) => reply_result(m),
            Err(_) => Err(json!({"message":"sidecar gone"})),
        }
    }

    /// Blocking form for the synchronous XHR paths. Call only off the main thread.
    pub fn request_blocking(&self, win: u64, ch: &str, args: String) -> Result<String, Value> {
        if !self.sidecar {
            return Err(no_handler(ch));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let id = self.register(Box::new(move |m| {
            let _ = tx.send(m);
        }));
        self.send(json!({"t":"sync","id":id,"win":win,"ch":ch,"args":args}));
        let wait = || rx.recv_timeout(Duration::from_secs(120));
        let got = match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(wait),
            _ => wait(),
        };
        match got {
            Ok(m) => reply_result(m),
            Err(_) => Err(json!({"message":"sendSync timeout or sidecar gone"})),
        }
    }

    pub fn winev(&self, win: u64, ev: &str, data: Option<Value>) {
        let mut m = json!({"t":"winev","win":win,"ev":ev});
        if let Some(d) = data {
            m["data"] = d;
        }
        self.send(m);
    }

    pub fn app_event(&self, ev: &str, data: Value) {
        self.send(json!({"t":"app","ev":ev,"data":data}));
    }

    pub fn shutdown(&self) {
        self.quitting.store(true, Ordering::SeqCst);
        self.write_now(&json!({"t":"quit"}));
    }
}

/// Native boot: a channel nobody answers. Logged once per channel (`PENNY_HOST_LOG`) so a run lists what is still missing.
pub fn no_handler(ch: &str) -> Value {
    static SEEN: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);
    if SEEN.lock().unwrap().get_or_insert_with(Default::default).insert(ch.to_string()) {
        log(&format!("native: no Rust handler for channel {ch}"));
    }
    json!({"message": format!("No handler registered for '{ch}' (Node-free boot: channel not ported)"), "code": "ENOHANDLER"})
}

fn reply_result(m: Value) -> Result<String, Value> {
    if m.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        Ok(match m.get("value") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => "{\"$x\":1}".to_string(), // undefined
            Some(v) => v.to_string(),
        })
    } else {
        Err(norm_error(m.get("error").cloned()))
    }
}

pub fn norm_error(e: Option<Value>) -> Value {
    match e {
        Some(Value::Object(o)) => Value::Object(o),
        Some(Value::String(s)) => json!({"message": s}),
        Some(v) if !v.is_null() => json!({"message": v.to_string()}),
        _ => json!({"message":"error"}),
    }
}

pub fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        let mut i = n;
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        format!("{}...", &s[..i])
    }
}

pub fn host(app: &AppHandle) -> Option<Arc<Host>> {
    app.try_state::<Arc<Host>>().map(|s| s.inner().clone())
}

// ---------------------------------------------------------------- stage 10.7 (agent bg): quit state, stdio, gpu, toasts

/// One stderr line that never panics (`eprintln!` panics when the pipe is gone and the release profile aborts on panic).
pub fn err_line(line: &str) {
    let mut e = std::io::stderr().lock();
    let _ = writeln!(e, "{line}");
}

static APP_QUITTING: AtomicBool = AtomicBool::new(false);
/// `app.openalgoBackground.quitting` for every module (set by `mods::background` when the quit sequence starts).
pub fn set_app_quitting(v: bool) {
    APP_QUITTING.store(v, Ordering::SeqCst);
}
pub fn app_quitting() -> bool {
    APP_QUITTING.load(Ordering::SeqCst)
}

/// `app.isPackaged`: the installed layout has an `app` folder next to the exe (rust-host/stage-pack.cjs); `PENNY_PACKAGED=1` forces it.
pub fn is_packaged() -> bool {
    std::env::var("PENNY_PACKAGED").as_deref() == Ok("1")
        || std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("app").is_dir())).unwrap_or(false)
}

/// app-icon.cjs `APP_ID` (AppUserModelID; toasts are shown under it).
pub fn app_user_model_id() -> String {
    format!("local.pennychart.rust.desktop{}", if is_packaged() { "" } else { ".dev" })
}

/// stdio-guard.cjs `install()`: a GUI start may outlive the terminal pipe that started it. When stdout / stderr is a pipe,
/// it is replaced by our own pipe whose reader copies to the original and silently drops everything once that fails
/// (Rust std reads the std handle on every write, so every `print!`/`eprintln!` in the process is covered).
/// Call once, early, only in the GUI start (never in `--ipc-harness` / `--mcp-server`, which speak over stdout).
#[cfg(windows)]
pub fn install_stdio_guard() {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{GetFileType, ReadFile, WriteFile, FILE_TYPE_PIPE};
    use windows::Win32::System::Console::{GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
    use windows::Win32::System::Pipes::CreatePipe;
    for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let Ok(orig) = GetStdHandle(which) else { continue };
            if orig.is_invalid() || orig.0.is_null() || GetFileType(orig) != FILE_TYPE_PIPE {
                continue;
            }
            let (mut r, mut w) = (HANDLE::default(), HANDLE::default());
            if CreatePipe(&mut r, &mut w, None, 0).is_err() {
                continue;
            }
            if SetStdHandle(which, w).is_err() {
                let _ = CloseHandle(r);
                let _ = CloseHandle(w);
                continue;
            }
            let (r, o) = (r.0 as usize, orig.0 as usize);
            std::thread::spawn(move || {
                let (r, o) = (HANDLE(r as *mut _), HANDLE(o as *mut _));
                let mut buf = [0u8; 8192];
                let mut dead = false;
                loop {
                    let mut n = 0u32;
                    if ReadFile(r, Some(&mut buf), Some(&mut n), None).is_err() || n == 0 {
                        break;
                    }
                    if !dead {
                        let mut wn = 0u32;
                        dead = WriteFile(o, Some(&buf[..n as usize]), Some(&mut wn), None).is_err();
                    }
                }
            });
        }
    }
}
#[cfg(not(windows))]
pub fn install_stdio_guard() {}

/// gpu-safe.cjs `apply()` for WebView2: the Chromium switches go in `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` (process-wide,
/// so every webview gets the same set, which WebView2 requires). Must run before the first webview is created.
/// wry's own default (`--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection`) is repeated because the variable
/// replaces the builder's arguments. A value the user set is left alone; one this app set (a relaunched host inherits it, with
/// [`OWN_ARGS`] as the mark) is replaced, so a changed compatibility mode counts after the app's own restart. Returns `active`
/// (gpu-safe on).
pub fn gpu_apply(safe: bool) -> bool {
    // main.cjs `appendSwitch('mute-audio')`: the app plays no sound at all (every window)
    // --auto-accept-this-tab-capture: screen-record.mjs records its own page (preferCurrentTab) without WebView2's picker
    let mut flags = vec!["--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection", "--mute-audio", "--auto-accept-this-tab-capture"];
    if safe {
        flags.extend(["--disable-gpu", "--disable-renderer-backgrounding", "--disable-background-timer-throttling"]);
    } else {
        flags.extend(["--enable-gpu-rasterization", "--disable-renderer-backgrounding", "--disable-background-timer-throttling", "--force_high_performance_gpu"]);
    }
    let now = std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS");
    if own_args(now.as_deref(), std::env::var_os(OWN_ARGS).as_deref()) {
        let v = flags.join(" ");
        std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", &v);
        std::env::set_var(OWN_ARGS, v);
    }
    safe
}
const OWN_ARGS: &str = "PENNY_WEBVIEW2_ARGS";
/// Not set, or still the value this app wrote.
fn own_args(now: Option<&std::ffi::OsStr>, mark: Option<&std::ffi::OsStr>) -> bool {
    now.is_none() || now == mark
}

/// The Start-menu shortcut "Penny Chart.lnk" of the installed app, made again when it is missing (uninstalling the Electron
/// version deletes the link of the same name; without it Windows shows no toasts). Same target and AppUserModelID as the
/// Tauri installer writes. Only for the exe that the uninstall entry in the registry belongs to. No JS counterpart.
#[cfg(windows)]
pub mod shortcut {
    use std::path::{Path, PathBuf};
    use windows::core::{w, Interface as _, HSTRING};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT};

    const NAME: &str = "Penny Chart.lnk";

    /// InstallLocation of the installer's uninstall entry (written with quotes).
    fn install_location() -> Option<String> {
        let (mut buf, mut n) = ([0u16; 1024], 2048u32);
        let r = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Penny Chart"), w!("InstallLocation"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut n))
        };
        r.is_ok().then(|| String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]))
    }
    /// The folder of `exe` is the registered install folder.
    pub fn installed(exe: &Path, location: &str) -> bool {
        let norm = |p: &str| p.trim_matches('"').trim_end_matches('\\').to_lowercase();
        let dir = exe.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        !dir.is_empty() && norm(location) == norm(&dir)
    }
    fn programs() -> Option<PathBuf> {
        unsafe {
            let p = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as _));
            s.map(PathBuf::from)
        }
    }
    pub fn create(lnk: &Path, exe: &Path, id: &str) -> windows::core::Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            l.SetPath(&HSTRING::from(exe.as_os_str()))?;
            if let Some(d) = exe.parent() {
                l.SetWorkingDirectory(&HSTRING::from(d.as_os_str()))?;
            }
            let s: IPropertyStore = l.cast()?;
            s.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(id))?;
            s.Commit()?;
            l.cast::<IPersistFile>()?.Save(&HSTRING::from(lnk.as_os_str()), true)
        }
    }
    #[cfg(test)]
    pub fn read(lnk: &Path) -> windows::core::Result<(String, String)> {
        use windows::Win32::System::Com::STGM_READ;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            l.cast::<IPersistFile>()?.Load(&HSTRING::from(lnk.as_os_str()), STGM_READ)?;
            let mut b = [0u16; 1024];
            l.GetPath(&mut b, std::ptr::null_mut(), 0)?;
            let s: IPropertyStore = l.cast()?;
            Ok((String::from_utf16_lossy(&b).trim_end_matches('\0').to_string(), s.GetValue(&PKEY_AppUserModel_ID)?.to_string()))
        }
    }
    /// The first start after an in-app update (`--after-update`, assets/nsis-hooks.nsh): the old Electron edition stays
    /// installed beside this one (Windows settings removes it), so its icons on the desktop, in the start menu and on the
    /// task bar are pointed here. Otherwise they keep opening the old version, which offers the same update again.
    fn adopt_old_links(exe: &Path) {
        use windows::Win32::System::Com::STGM_READWRITE;
        use windows::Win32::UI::Shell::FOLDERID_Desktop;
        let mut dirs: Vec<PathBuf> = programs().into_iter().collect();
        unsafe {
            if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) {
                dirs.extend(p.to_string().ok().map(PathBuf::from));
                CoTaskMemFree(Some(p.0 as _));
            }
        }
        if let Some(a) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(a).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar"));
        }
        for lnk in dirs.iter().filter_map(|d| std::fs::read_dir(d).ok()).flatten().flatten().map(|e| e.path()) {
            if !lnk.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
                continue;
            }
            let r = unsafe { retarget(&lnk, exe, STGM_READWRITE) };
            match r {
                Ok(true) => super::log(&format!("shortcut of the old version now opens this one: {}", lnk.file_name().unwrap_or_default().to_string_lossy())),
                Ok(false) => {}
                Err(e) => super::log(&format!("shortcut {}: {e}", lnk.display())),
            }
        }
    }
    const OLD_EXE: &str = "penny chart beta.exe";
    unsafe fn retarget(lnk: &Path, exe: &Path, mode: windows::Win32::System::Com::STGM) -> windows::core::Result<bool> {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let f: IPersistFile = l.cast()?;
        f.Load(&HSTRING::from(lnk.as_os_str()), mode)?;
        let mut b = [0u16; 1024];
        l.GetPath(&mut b, std::ptr::null_mut(), 0)?;
        let target = String::from_utf16_lossy(&b).trim_end_matches('\0').to_lowercase();
        if Path::new(&target).file_name().and_then(|n| n.to_str()) != Some(OLD_EXE) {
            return Ok(false);
        }
        l.SetPath(&HSTRING::from(exe.as_os_str()))?;
        l.SetArguments(w!(""))?;
        l.SetIconLocation(&HSTRING::from(exe.as_os_str()), 0)?;
        if let Some(d) = exe.parent() {
            l.SetWorkingDirectory(&HSTRING::from(d.as_os_str()))?;
        }
        let s: IPropertyStore = l.cast()?;
        s.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(super::app_user_model_id().as_str()))?;
        s.Commit()?;
        f.Save(&HSTRING::from(lnk.as_os_str()), true)?;
        Ok(true)
    }
    /// Called once at the start, off the main thread. Also looks for the link in a subfolder the installer may have used.
    pub fn repair() {
        let Ok(exe) = std::env::current_exe() else { return };
        if !install_location().is_some_and(|l| installed(&exe, &l)) {
            return;
        }
        if std::env::args().any(|a| a == "--after-update") {
            adopt_old_links(&exe);
        }
        let Some(dir) = programs() else { return };
        let sub = std::fs::read_dir(&dir).into_iter().flatten().flatten().any(|e| e.path().join(NAME).is_file());
        if sub || dir.join(NAME).exists() {
            return;
        }
        match create(&dir.join(NAME), &exe, &super::app_user_model_id()) {
            Ok(()) => super::log("start menu shortcut was missing: made again"),
            Err(e) => super::log(&format!("start menu shortcut: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    #[test]
    fn webview_args_owner() {
        let (a, b) = (OsStr::new("--a"), OsStr::new("--b"));
        assert!(own_args(None, None) && own_args(None, Some(a)) && own_args(Some(a), Some(a)));
        assert!(!own_args(Some(a), None) && !own_args(Some(b), Some(a)));
    }
    #[cfg(windows)]
    #[test]
    fn shortcut_round_trip() {
        use std::path::Path;
        assert!(shortcut::installed(Path::new(r"C:\P\Penny Chart\penny-chart-rust.exe"), "\"c:\\p\\penny chart\""));
        assert!(!shortcut::installed(Path::new(r"D:\x\penny-chart-rust.exe"), "\"C:\\P\\Penny Chart\""));
        let exe = std::env::current_exe().unwrap();
        let lnk = std::env::temp_dir().join(format!("penny-lnk-{}.lnk", std::process::id()));
        shortcut::create(&lnk, &exe, "local.pennychart.rust.desktop").unwrap();
        let (p, id) = shortcut::read(&lnk).unwrap();
        let _ = std::fs::remove_file(&lnk);
        assert_eq!((p.to_lowercase(), id), (exe.to_string_lossy().to_lowercase(), "local.pennychart.rust.desktop".to_string()));
    }
}

/// Desktop notifications (Electron `Notification`): Windows toasts under `app_user_model_id()`.
/// Windows shows a toast of an unpackaged app only when a Start-menu shortcut carries that AppUserModelID (the installer's job).
#[cfg(windows)]
pub mod toast {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use windows::core::{IInspectable, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastDismissedEventArgs, ToastNotification, ToastNotificationManager, ToastNotifier};

    pub type OnClick = Arc<dyn Fn() + Send + Sync>;
    struct Live {
        notifier: ToastNotifier,
        toast: ToastNotification,
    }
    // WinRT toast objects are agile; kept only so they can be hidden at quit (Electron: will-quit closes them).
    struct Holder(Live);
    unsafe impl Send for Holder {}
    static LIVE: Mutex<Option<HashMap<u64, Holder>>> = Mutex::new(None);
    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn esc(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }
    fn forget(id: u64) {
        if let Some(m) = LIVE.lock().unwrap().as_mut() {
            m.remove(&id);
        }
    }
    /// WinRT calls run on their own MTA thread (tokio workers are not COM-initialised).
    fn on_mta<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
            }
            f()
        })
        .join()
        .ok()
    }

    /// Shows one toast. `on_click` runs when the person clicks it. False when Windows refused it.
    pub fn show(title: &str, body: &str, silent: bool, on_click: Option<OnClick>) -> bool {
        let xml = format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual>{}</toast>",
            esc(title),
            esc(body),
            if silent { "<audio silent=\"true\"/>" } else { "" }
        );
        let aumid = super::app_user_model_id();
        on_mta(move || -> windows::core::Result<()> {
            let doc = XmlDocument::new()?;
            doc.LoadXml(&HSTRING::from(xml))?;
            let toast = ToastNotification::CreateToastNotification(&doc)?;
            let id = NEXT.fetch_add(1, Ordering::SeqCst);
            toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, _| {
                forget(id);
                if let Some(f) = &on_click {
                    f();
                }
                Ok(())
            }))?;
            toast.Dismissed(&TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(move |_, _| {
                forget(id);
                Ok(())
            }))?;
            let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid))?;
            notifier.Show(&toast)?;
            LIVE.lock().unwrap().get_or_insert_with(HashMap::new).insert(id, Holder(Live { notifier, toast }));
            Ok(())
        })
        .map(|r| r.is_ok())
        .unwrap_or(false)
    }

    /// will-quit: close every toast this run showed.
    pub fn close_all() {
        let all: Vec<Holder> = LIVE.lock().unwrap().take().map(|m| m.into_values().collect()).unwrap_or_default();
        if all.is_empty() {
            return;
        }
        on_mta(move || {
            for h in all {
                let _ = h.0.notifier.Hide(&h.0.toast);
            }
        });
    }
}
#[cfg(not(windows))]
pub mod toast {
    pub type OnClick = std::sync::Arc<dyn Fn() + Send + Sync>;
    pub fn show(_title: &str, _body: &str, _silent: bool, _on_click: Option<OnClick>) -> bool {
        false
    }
    pub fn close_all() {}
}
