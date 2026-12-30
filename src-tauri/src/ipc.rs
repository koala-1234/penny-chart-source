//! Stage 10 (Node removal): IPC channels answered by Rust inside the host instead of the Node sidecar.
//! `penny_invoke` / `penny_send` / the sendSync scheme look a channel up here first and fall back to the sidecar
//! only when no Rust handler is registered. Arguments and results use the tagged JSON of `rust-host/codec.cjs`
//! (bytes `$u`, undefined `$x`, dates `$d`, ...); handlers get the decoded JSON array with the tags still in place
//! and use the helpers below to read or build tagged values.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, EventTarget};

pub type Res = Result<Value, Value>;
pub type HFut = Pin<Box<dyn Future<Output = Res> + Send>>;
pub type Handler = Arc<dyn Fn(Call) -> HFut + Send + Sync>;
pub type SyncHandler = Arc<dyn Fn(Call) -> Res + Send + Sync>;

/// What every handler can reach: app handle, app root (renderer/locales...), userData folder.
pub struct Ctx {
    /// None in the headless contract-test harness (`--ipc-harness`).
    pub app: Option<AppHandle>,
    pub root: PathBuf,
    pub user_data: PathBuf,
    pub version: String,
}

impl Ctx {
    /// `webContents.send(ch, ...args)` to one window (`win` id as used by the sidecar; label `w<id>`).
    pub fn emit(&self, win: u64, ch: &str, args: Vec<Value>) {
        let payload = json!({"ch": ch, "args": Value::Array(args).to_string()});
        match &self.app {
            Some(app) => {
                let _ = app.emit_to(EventTarget::webview_window(crate::wins::label(win)), "penny-ipc", payload);
            }
            None => harness_event(win, &payload),
        }
    }
    /// Same to every window that has the bridge.
    pub fn emit_all(&self, ch: &str, args: Vec<Value>) {
        let payload = json!({"ch": ch, "args": Value::Array(args).to_string()});
        match &self.app {
            Some(app) => {
                let _ = app.emit("penny-ipc", payload);
            }
            None => harness_event(0, &payload),
        }
    }
}

pub struct Call {
    pub ctx: Arc<Ctx>,
    pub win: u64,
    pub args: Vec<Value>,
}

impl Call {
    pub fn arg(&self, i: usize) -> &Value {
        self.args.get(i).filter(|v| !is_undef(v)).unwrap_or(&Value::Null)
    }
}

/// Turn of the first poll of each invoke handler (see `Router::invoke`).
static INVOKE_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Channels whose Rust handler does several ms of file work before its first await (measured at startup, test profile):
/// they skip the turn and run on a blocking thread. Their replies may come after later calls, as before the turn existed.
const OFF_TURN: &[&str] = &["market:download-state", "alpaca:status", "ai:status", "ai:models", "news:get", "flow:history", "lan-sync:status"];

/// `PENNY_IPC_TRACE` set: one log line per invoke / sendSync with its arrival time (epoch ms, comparable with the page's
/// `performance.timeOrigin + now()`), the wait for the turn, the first poll and the whole handler, in µs. Diagnostics only.
pub fn trace_on() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("PENNY_IPC_TRACE").is_some())
}
pub fn epoch_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}
fn trace(kind: &str, ch: &str, at: f64, t0: std::time::Instant, wait: u128, first: u128) {
    crate::host::log(&format!("[ipctrace] {kind} {ch} at={at:.2} wait={wait} first={first} total={}", t0.elapsed().as_micros()));
}

#[derive(Default)]
pub struct Router {
    invoke: HashMap<String, Handler>,
    send: HashMap<String, Handler>,
    sync: HashMap<String, SyncHandler>,
}

impl Router {
    pub fn handle<F, Fut>(&mut self, ch: &str, f: F)
    where
        F: Fn(Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Res> + Send + 'static,
    {
        self.invoke.insert(ch.into(), Arc::new(move |c| Box::pin(f(c))));
    }
    /// `ipcMain.on` for `ipcRenderer.send` (result ignored).
    pub fn on<F, Fut>(&mut self, ch: &str, f: F)
    where
        F: Fn(Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Res> + Send + 'static,
    {
        self.send.insert(ch.into(), Arc::new(move |c| Box::pin(f(c))));
    }
    /// `ipcMain.on` answering `ipcRenderer.sendSync` (`event.returnValue`).
    pub fn on_sync<F>(&mut self, ch: &str, f: F)
    where
        F: Fn(Call) -> Res + Send + Sync + 'static,
    {
        self.sync.insert(ch.into(), Arc::new(f));
    }
    pub fn channels(&self) -> Vec<String> {
        let mut v: Vec<String> = self.invoke.keys().chain(self.send.keys()).chain(self.sync.keys()).cloned().collect();
        v.sort();
        v.dedup();
        v
    }
    /// The argument list. Text that is not a JSON array fails the call: a handler must never run as if it got no arguments.
    /// (shim.js already sends half of a cut emoji as U+FFFD, the one thing a page can put into JSON that serde_json refuses.)
    fn args(ch: &str, raw: &str) -> Result<Vec<Value>, Value> {
        let e = match serde_json::from_str::<Value>(raw) {
            Ok(Value::Array(a)) => return Ok(a),
            Ok(_) => "not an array".to_string(),
            Err(e) => e.to_string(),
        };
        crate::host::log(&format!("ipc {ch}: unreadable arguments: {e}"));
        Err(json!({"message": format!("{ch}: unreadable arguments ({e})"), "code": "EARGS"}))
    }
    /// Some(result as encoded string) when Rust owns the channel.
    pub async fn invoke(&self, ctx: &Arc<Ctx>, win: u64, ch: &str, raw: &str) -> Option<Result<String, Value>> {
        let h = self.invoke.get(ch)?.clone();
        let tr = trace_on().then(|| (epoch_ms(), std::time::Instant::now()));
        let args = match Self::args(ch, raw) {
            Ok(a) => a,
            Err(e) => return Some(Err(e)),
        };
        let mut fut = h(Call { ctx: ctx.clone(), win, args });
        if OFF_TURN.contains(&ch) {
            // the JS handler only reads memory; the port reads files before its first await (up to ~85 ms): run it on a
            // blocking thread so it holds neither the turn below nor a runtime worker
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                if rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                    let r = match tokio::task::spawn_blocking(move || rt.block_on(fut)).await {
                        Ok(r) => r,
                        Err(e) => Err(json!({"message": e.to_string()})),
                    };
                    let out = r.map(out_text).map_err(norm_err);
                    if let Some((at, t0)) = tr {
                        trace("off", ch, at, t0, 0, 0);
                    }
                    return Some(out);
                }
            }
        }
        // Electron runs every ipcMain handler on its one main thread, in arrival order, up to the handler's first await:
        // the reply of a handler that does not wait (broker:save, presentation:get...) can never overtake the reply of
        // one called before it. Pages rely on that order (the startup free/sample remount), so the first poll of each
        // handler is taken in arrival order here (tokio's Mutex is FIFO); what follows an await still runs freely.
        let (first, wait, poll) = {
            let _turn = INVOKE_ORDER.lock().await;
            let tw = tr.map(|(_, t0)| (t0.elapsed().as_micros(), std::time::Instant::now()));
            let p = std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx))).await;
            (p, tw.map_or(0, |x| x.0), tw.map_or(0, |x| x.1.elapsed().as_micros()))
        };
        let r = match first {
            std::task::Poll::Ready(r) => r,
            std::task::Poll::Pending => fut.await,
        };
        let out = r.map(out_text).map_err(norm_err);
        if let Some((at, t0)) = tr {
            trace("inv", ch, at, t0, wait, poll);
        }
        Some(out)
    }
    pub fn send(&self, ctx: &Arc<Ctx>, win: u64, ch: &str, raw: &str) -> bool {
        let Some(h) = self.send.get(ch).cloned() else { return false };
        let Ok(args) = Self::args(ch, raw) else { return true }; // owned here, logged, not run
        let call = Call { ctx: ctx.clone(), win, args };
        let ch = ch.to_string();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = h(call).await {
                crate::host::log(&format!("send {ch} failed: {e}"));
            }
        });
        true
    }
    pub fn sync(&self, ctx: &Arc<Ctx>, win: u64, ch: &str, raw: &str) -> Option<Result<String, Value>> {
        let h = self.sync.get(ch)?;
        Some(Self::args(ch, raw).and_then(|args| h(Call { ctx: ctx.clone(), win, args })).map(out_text).map_err(norm_err))
    }
}

/// Marks a handler result that is already the JSON text of its value (`raw_json`). `Router::invoke`/`sync` pass that text
/// on as is, so a cached reply is not parsed and serialised again. Only these two outlets see the mark.
const RAW_TAG: &str = "\u{0}penny-raw-json\u{0}";
pub fn raw_json(text: &str) -> Value {
    Value::String(format!("{RAW_TAG}{text}"))
}
/// The text of a `raw_json` value.
pub fn raw_text(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => s.strip_prefix(RAW_TAG),
        _ => None,
    }
}
/// `{"ok":true,"data":d}`. A `raw_json` `d` stays text unless it holds a `{"$...` object, which the codec would need
/// wrapped: then it is parsed and goes through `finish` like any value.
pub fn ok_envelope(d: Value, finish: impl FnOnce(Value) -> Value) -> Value {
    if let Some(t) = raw_text(&d) {
        if !t.contains("{\"$") {
            return raw_json(&format!("{{\"ok\":true,\"data\":{t}}}"));
        }
        let v = serde_json::from_str(t).unwrap_or(Value::Null);
        return json!({"ok": true, "data": finish(v)});
    }
    json!({"ok": true, "data": finish(d)})
}
fn out_text(v: Value) -> String {
    match v {
        Value::String(mut s) if s.starts_with(RAW_TAG) => {
            s.drain(..RAW_TAG.len());
            s
        }
        v => v.to_string(),
    }
}

fn norm_err(e: Value) -> Value {
    match e {
        Value::Object(_) => e,
        Value::String(s) => json!({"message": s}),
        other => json!({"message": other.to_string()}),
    }
}

// ---- tagged-value helpers (same tags as rust-host/codec.cjs) ----
pub fn undef() -> Value {
    json!({"$x": 1})
}
pub fn is_undef(v: &Value) -> bool {
    v.as_object().is_some_and(|o| o.len() == 1 && o.contains_key("$x"))
}
pub fn bytes(b: &[u8]) -> Value {
    use base64::Engine as _;
    json!({"$u": base64::engine::general_purpose::STANDARD.encode(b)})
}
pub fn get_bytes(v: &Value) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let s = v.get("$u")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}
/// Error as the renderer sees a rejected `ipcRenderer.invoke` (Electron puts the message into the rejection).
pub fn err(msg: impl Into<String>) -> Value {
    json!({"message": msg.into()})
}
/// A plain JSON value that may contain keys starting with '$' must be wrapped like codec.cjs does (`$o`).
/// Use for any value whose object keys come from user data.
pub fn wrap(v: Value) -> Value {
    const TAGS: [&str; 10] = ["$u", "$d", "$n", "$x", "$e", "$m", "$s", "$b", "$o", "$a"];
    match v {
        Value::Array(a) => Value::Array(a.into_iter().map(wrap).collect()),
        Value::Object(o) => {
            let single_tag = o.len() == 1 && o.keys().next().is_some_and(|k| TAGS.contains(&k.as_str()));
            let inner: serde_json::Map<String, Value> = o.into_iter().map(|(k, x)| (k, wrap(x))).collect();
            if single_tag {
                json!({"$o": Value::Object(inner)})
            } else {
                Value::Object(inner)
            }
        }
        Value::Number(n) => Value::Number(n),
        other => other,
    }
}
/// Inverse of `wrap` for arguments coming from the page (plain JSON only: tags other than `$o`/`$x` are left as-is).
pub fn unwrap(v: Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.into_iter().map(unwrap).collect()),
        Value::Object(mut o) => {
            if o.len() == 1 {
                if let Some(inner) = o.remove("$o") {
                    return match inner {
                        Value::Object(m) => Value::Object(m.into_iter().map(|(k, x)| (k, unwrap(x))).collect()),
                        x => x,
                    };
                }
                if o.contains_key("$x") {
                    return Value::Null;
                }
            }
            Value::Object(o.into_iter().filter(|(_, x)| !is_undef(x)).map(|(k, x)| (k, unwrap(x))).collect())
        }
        other => other,
    }
}

pub fn user_data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("PENNY_USER_DATA").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    appdata.join("penny-chart-rust")
}

/// Built once at setup; `mods::register_all` adds every Rust-owned channel.
pub fn build(app: Option<&AppHandle>, root: PathBuf) -> (Arc<Ctx>, Arc<Router>) {
    let ctx = Arc::new(Ctx { app: app.cloned(), root, user_data: user_data_dir(), version: env!("CARGO_PKG_VERSION").into() });
    let mut r = Router::default();
    if std::env::var("PENNY_RUST_IPC_OFF").map(|v| v != "all").unwrap_or(true) {
        crate::mods::register_all(&mut r, &ctx);
        // stage 10.7 Node-free boot: the channels main.cjs itself registered (app:test-mode, transfer:restart, ...)
        if app.is_some() && crate::boot::native() {
            crate::boot::register(&mut r, &ctx);
        }
    }
    if let Ok(off) = std::env::var("PENNY_RUST_IPC_OFF") {
        for ch in off.split(',') {
            r.invoke.remove(ch);
            r.send.remove(ch);
            r.sync.remove(ch);
        }
    }
    crate::host::log(&format!("rust ipc: {} channels", r.channels().len()));
    (ctx, Arc::new(r))
}

fn harness_event(win: u64, payload: &Value) {
    use std::io::Write as _;
    let line = json!({"event": payload["ch"], "win": win, "args": payload["args"]}).to_string();
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{line}");
    let _ = o.flush();
}

/// `penny-chart-rust.exe --ipc-harness`: no windows, no sidecar. Reads NDJSON `{id, kind?:"invoke"|"send"|"sync", ch, win?, args}`
/// (`args` = codec-encoded array string) from stdin and writes `{id, ok, value|error}` per line; emitted events are
/// `{event, win, args}` lines. Used by rust-host/tests/contract-*.cjs to compare Rust handlers with the JS originals.
pub fn run_harness() {
    use std::io::{BufRead as _, Write as _};
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let root = crate::host::app_root();
        crate::mods::main_locale::init(&root, &user_data_dir());
        let (ctx, router) = build(None, root);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        // requests run one after another, in order (tests rely on it); `"parallel":true` spawns
        while let Some(line) = rx.recv().await {
            let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
            if m.get("quit").is_some() {
                break;
            }
            let (ctx, router) = (ctx.clone(), router.clone());
            let parallel = m.get("parallel").and_then(|v| v.as_bool()).unwrap_or(false);
            let job = async move {
                let id = m["id"].clone();
                let ch = m["ch"].as_str().unwrap_or("").to_string();
                let win = m["win"].as_u64().unwrap_or(1);
                let args = m["args"].as_str().unwrap_or("[]").to_string();
                let r = match m["kind"].as_str().unwrap_or("invoke") {
                    "send" => Some(if router.send(&ctx, win, &ch, &args) { Ok("{\"$x\":1}".to_string()) } else { Err(json!({"message":"no handler"})) }),
                    "sync" => router.sync(&ctx, win, &ch, &args),
                    _ => router.invoke(&ctx, win, &ch, &args).await,
                };
                let out = match r {
                    Some(Ok(v)) => json!({"id": id, "ok": true, "value": v}),
                    Some(Err(e)) => json!({"id": id, "ok": false, "error": e}),
                    None => json!({"id": id, "ok": false, "error": {"message": format!("no rust handler for {ch}"), "code": "ENOHANDLER"}}),
                };
                let mut o = std::io::stdout().lock();
                let _ = writeln!(o, "{out}");
                let _ = o.flush();
            };
            if parallel {
                tokio::spawn(job);
            } else {
                job.await;
            }
        }
    });
}

/// Folder of the app exe (`path.dirname(app.getPath('exe'))`); `PENNY_EXE_DIR` overrides it in contract tests.
pub fn exe_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("PENNY_EXE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_default()
}
