//! Port of `agent-bridge.cjs` (Claude Code / Codex / OpenCode / Grok integration):
//! 1. the token-protected 127.0.0.1 relay (`POST /tool`, `agent-bridge.json` = `{port,token,pid}`) that the MCP server
//!    (`penny-chart-rust.exe --mcp-server`, see mcp_server.rs) forwards tool calls to; tools run in the requesting
//!    window's page (`window.agentBridge.run`) or as a screenshot of it;
//! 2. the AI panel runs: the local claude / codex / opencode / grok CLI (tokio::process, same arguments, environment,
//!    stdin, streamed `ai:event`s, `taskkill /T /F` cancel) and the xAI API loop (grok_engine.rs);
//! 3. channels `ai:models`, `ai:grok-save`, `ai:status`, `ai:settings-get`, `ai:settings-save`, `ai:probe`, `ai:guide`,
//!    `ai:register`, `ai:run`, `voice:dictate`, `ai:cancel` (all `{ok,data}` / `{ok:false,error:{message}}`), using
//!    ai_settings.rs / grok_settings.rs, plus `__ai:run-relay` for runs started by trading-agents in the sidecar.
//!
//! Differences from the JS (by design, plan 12.2 F):
//! - MCP launch command is `<this exe> --mcp-server` with env `OPENALGO_BRIDGE_FILE` only (JS: `<electron exe>
//!   <userData>/mcp/openalgo-mcp.cjs` with `ELECTRON_RUN_AS_NODE=1`). This applies to `claude mcp add`, `codex mcp add`,
//!   the per-window `mcp/claude-mcp-<id>.json`, codex `-c mcp_servers.openalgo-rust.args=['--mcp-server']`, the
//!   OpenCode config and `activeMcpEnv`. `mcp/openalgo-mcp.cjs` is no longer written; `ai:status.mcpScript` is
//!   `"--mcp-server"`. `claudeMcp` / `bridgeMatches` also require the `--mcp-server` argument in the registration (an
//!   older node-script registration of the same exe would otherwise start the GUI).
//! - Children get CREATE_NO_WINDOW (Node `windowsHide` = SW_HIDE). Spawn / network / JSON.parse error texts are Rust's.
//! - Page calls (`executeJavaScript`) go through the shim's `__pennyEval` with a 10 min limit (Electron: none).
//! - Trading tools (`get_trading_access`, `get_accounts`, `get_orders`, `place_order`, `cancel_order`) and
//!   `ai:status.orderAccess` are ai_trading.rs over toss_backend's OrderService (batch 10.6; JS `require('./ai-trading.cjs')
//!   ({settings:aiSettings.get,...trading})`).
//! - STAGE10-TODO(toss-backend, window-manager): `app.openalgoHistoryTools` (`get_history_coverage`, `download_history`,
//!   `download_status`) and the requester -> target window rule (`openalgoPanel`, main window) live in the sidecar:
//!   asked through `__ai:sidecar-tool`, `__ai:target` of `rust-host/hosted/agent-bridge.cjs`. Without a sidecar: no
//!   history tools, target = window `w<id>` if open, main = window 1.
//! - Relay: a non-ASCII Authorization header gets 401 (Node threw in timingSafeEqual); replies carry `Connection: close`.
//! Contract-test mode (headless harness + `PENNY_S10_TEST=1`): fake windows 1 (main), 2 (panel), 3 and a fake page
//! (`{tool,args,win}`, `args.fail` rejects, `args.undef` gives undefined, screenshot = "PNG" 3x2), same as the JS fake
//! in rust-host/tests/contract-s10-ai.cjs; `PENNY_S10_MCP_SERVER=1` turns the harness process into the MCP server.
use super::ai_common::*;
use super::main_locale::t;
use crate::ipc::{Call, Ctx, Router};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The relay accepts exactly the MCP tool names (agent-bridge's TOOLS set equals mcp-server's list; the test checks it).
fn relay_tool(name: &str) -> bool {
    super::mcp_server::tools().iter().any(|t| t["name"] == name)
}
const SIDECAR_TOOLS: [&str; 3] = ["get_history_coverage", "download_history", "download_status"];
const MAX_ATTACH: usize = 40; // the AI chat stops at 20 files itself; a TradingAgents run sends up to 20 images and 20 files
const MAX_ATTACH_BYTES: usize = 25 * 1024 * 1024;
const CLAUDE_ALLOW: [&str; 11] = ["mcp__openalgo-rust", "Read", "Write", "Edit", "Glob", "Grep", "WebSearch", "WebFetch", "Bash(python:*)", "Bash(python3:*)", "Bash(py:*)"];
const CLAUDE_DENY: [&str; 17] =
    ["rm", "rmdir", "del", "erase", "rd", "Remove-Item", "format", "diskpart", "shutdown", "mkfs", "dd", "reg", "takeown", "icacls", "cipher", "vssadmin", "bcdedit"];
pub const MCP_ARG: &str = "--mcp-server";

fn rx(p: &'static str) -> regex::Regex {
    static C: OnceLock<Mutex<HashMap<&'static str, regex::Regex>>> = OnceLock::new();
    let mut g = C.get_or_init(Default::default).lock().unwrap();
    g.entry(p).or_insert_with(|| regex::Regex::new(p).unwrap()).clone()
}
fn l(key: &str) -> String {
    t(key, &[])
}

/// Spawn on the runtime we are in (harness) or Tauri's (app).
fn spawn_task<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn(f);
        }
        Err(_) => {
            tauri::async_runtime::spawn(f);
        }
    }
}

/// Where `ai:event`s of a run go: the requesting window, or the sidecar (trading-agents' fake sender).
#[derive(Clone, Copy)]
pub enum Sink {
    Window(u64),
    Sidecar,
}

#[derive(Default)]
struct Job {
    cancelled: AtomicBool,
    pid: Mutex<Option<u32>>,
    abort: Cancel,
    spawned: AtomicBool,
    reported: AtomicBool,
}

struct Att {
    file: String,
    name: String,
    earlier: bool,
    image: bool,
    text: String,
}

pub struct Bridge {
    ctx: Arc<Ctx>,
    bridge_file: PathBuf,
    mcp_dir: PathBuf,
    workspace: PathBuf,
    mcp_command: String,
    codex_home: PathBuf,
    token: String,
    pub settings: super::ai_settings::Settings,
    pub grok: super::grok_settings::GrokSettings,
    opencode: super::opencode_engine::Engine,
    runs: Mutex<HashMap<String, Arc<Job>>>,
    auth_cache: Mutex<Option<(Instant, Value)>>,
    status_cache: Mutex<Option<(Instant, Value)>>,
    status_lock: tokio::sync::Mutex<()>,
    relay_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>,
    test: bool,
}

static BRIDGE: OnceLock<Arc<Bridge>> = OnceLock::new();

/// The bridge (created on first use in the harness, at register time in the app).
pub fn bridge(ctx: &Arc<Ctx>) -> Arc<Bridge> {
    BRIDGE.get_or_init(|| Bridge::new(ctx)).clone()
}

impl Bridge {
    fn new(ctx: &Arc<Ctx>) -> Arc<Bridge> {
        let dir = ctx.user_data.clone();
        let mcp_dir = dir.join("mcp");
        let workspace = dir.join("ai-workspace");
        let _ = std::fs::create_dir_all(&mcp_dir);
        let _ = std::fs::create_dir_all(&workspace);
        let mut raw = [0u8; 24];
        let _ = getrandom::getrandom(&mut raw);
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let codex_home = std::env::var("CODEX_HOME").ok().filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".codex"));
        let b = Arc::new(Bridge {
            ctx: ctx.clone(),
            bridge_file: dir.join("agent-bridge.json"),
            mcp_dir,
            workspace,
            mcp_command: std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
            codex_home,
            token,
            settings: super::ai_settings::Settings::new(dir.join("ai-settings.json")),
            grok: super::grok_settings::GrokSettings::new(dir.join("grok-connection.json")),
            opencode: Default::default(),
            runs: Default::default(),
            auth_cache: Default::default(),
            status_cache: Default::default(),
            status_lock: Default::default(),
            relay_tx: Default::default(),
            test: test_mode(ctx),
        });
        let s = b.clone();
        spawn_task(async move { s.serve().await });
        // the Host is managed only after the router is built (register runs inside it), so it is looked up per event
        {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            *b.relay_tx.lock().unwrap() = Some(tx);
            let s = b.clone();
            // events of sidecar-started runs, in order
            spawn_task(async move {
                while let Some(ev) = rx.recv().await {
                    if let Some(h) = s.host() {
                        let _ = h.request("invoke", 0, "__ai:event-relay", json!([ev]).to_string()).await;
                    }
                }
            });
        }
        b
    }

    fn host(&self) -> Option<Arc<crate::host::Host>> {
        self.ctx.app.as_ref().and_then(crate::host::host).filter(|h| h.has_sidecar())
    }
    fn mcp_env(&self) -> Vec<(String, String)> {
        vec![("OPENALGO_BRIDGE_FILE".into(), self.bridge_file.to_string_lossy().into())]
    }
    fn mcp_script(&self) -> String {
        MCP_ARG.into()
    }

    // ---------------------------------------------------------------- sidecar (modules still in JS)
    /// None: no sidecar. Some(Err): the JS handler threw.
    async fn sidecar(&self, ch: &str, args: Value) -> Option<Result<Option<Value>, String>> {
        let h = self.host()?;
        Some(match h.request("invoke", 0, ch, args.to_string()).await {
            Ok(s) => Ok(serde_json::from_str::<Value>(&s).ok().and_then(|v| from_tagged(&v))),
            Err(e) => Err(js_str(e.get("message"))),
        })
    }
    async fn order_access(&self) -> Value {
        super::hub_common::strip_undef(&self.trading().state())
    }
    /// `aiTrading = require('./ai-trading.cjs')({settings: aiSettings.get, ...trading})` (trading = registerToss's
    /// `{orders, quotes}`); the AI settings are read live for every check.
    fn trading(&self) -> Arc<super::ai_trading::Trading> {
        super::ai_trading::Trading::new(
            Arc::new(|| BRIDGE.get().map(|b| b.settings.get()).unwrap_or(Value::Null)),
            super::toss_backend::order_service(),
            Arc::new(|symbol: String| Box::pin(async move { super::toss_backend::quotes(&symbol).await })),
        )
    }

    // ---------------------------------------------------------------- tools
    async fn target(&self, window_id: Option<&Value>) -> Result<u64, String> {
        let wanted = window_id.filter(|v| truthy(Some(v))).map(|v| js_str(Some(v)));
        if self.test {
            return match wanted.as_deref() {
                None | Some("1") | Some("2") => Ok(1),
                Some("3") => Ok(3),
                _ => Err(l("en103.main.agentBridge.requesterClosed")),
            };
        }
        // window_manager (plan 10.7) knows the main window and the panel windows once it has its root
        if self.ctx.app.is_some() && super::win_common::root().is_some() {
            return super::window_manager::agent_target(&self.ctx, window_id);
        }
        let arg = window_id.cloned().map(|v| ipc_value(Some(v))).unwrap_or_else(crate::ipc::undef);
        if let Some(r) = self.sidecar("__ai:target", json!([arg])).await {
            return r.and_then(|v| v.and_then(|v| v.as_u64()).ok_or_else(|| l("en103.main.agentBridge.requesterClosed")));
        }
        let open = |id: u64| {
            self.ctx.app.as_ref().is_some_and(|app| {
                use tauri::Manager as _;
                app.get_webview_window(&crate::wins::label(id)).is_some()
            })
        };
        match wanted {
            Some(w) => w.parse::<u64>().ok().filter(|id| open(*id)).ok_or_else(|| l("en103.main.agentBridge.requesterClosed")),
            None => open(1).then_some(1).ok_or_else(|| l("en103.main.agentBridge.mainClosed")),
        }
    }

    /// `runTool(name, args, windowId)`; Ok(None) = undefined.
    pub async fn run_tool(&self, name: &str, args: Value, window_id: Option<Value>) -> Result<Option<Value>, String> {
        if super::security::locked() {
            return Err(l("en103.main.agentBridge.appLocked"));
        }
        let args = if truthy(Some(&args)) { args } else { json!({}) };
        if super::ai_trading::TOOLS.contains(&name) {
            let r = self.trading().tool(name, &args).await.unwrap_or_else(|| Err(super::hub_common::ApiErr::new("not a trading tool")));
            return r.map(|v| Some(super::hub_common::strip_undef(&v))).map_err(|e| e.message);
        }
        if SIDECAR_TOOLS.contains(&name) {
            if let Some(r) = self.sidecar("__ai:sidecar-tool", json!([name, crate::ipc::wrap(args.clone())])).await {
                let v = r?.unwrap_or(Value::Null);
                if v.get("found") == Some(&json!(true)) {
                    return Ok(v.get("data").cloned());
                }
            } else if !self.test && self.ctx.app.is_some() {
                // 10.7 Node-free boot: `app.openalgoHistoryTools` is toss_backend in this process
                if let Some(r) = super::toss_backend::history_tools(name, args.clone()).await {
                    return r.map(|v| Some(super::hub_common::strip_undef(&v))).map_err(|e| e.message);
                }
            }
        }
        let target = self.target(window_id.as_ref()).await?;
        if self.test {
            if name == "screenshot" {
                return Ok(Some(json!({"png": "UE5H", "width": 3, "height": 2})));
            }
            if let Some(f) = args.get("fail") {
                return Err(js_str(Some(f)));
            }
            if args.get("undef") == Some(&json!(true)) {
                return Ok(None);
            }
            return Ok(Some(json!({"tool": name, "args": args, "win": target})));
        }
        if name == "screenshot" {
            return self.screenshot(target).await;
        }
        let code = format!(
            "window.agentBridge.run({},{}).then(data=>({{ok:true,data}}),e=>({{ok:false,error:String(e?.message||e)}}))",
            js_json(&json!(name), None),
            js_json(&args, None)
        );
        let r = self.eval(target, code).await?.unwrap_or(Value::Null);
        if truthy(r.get("ok")) {
            Ok(r.get("data").cloned())
        } else {
            Err(js_str(r.get("error")))
        }
    }

    async fn screenshot(&self, win: u64) -> Result<Option<Value>, String> {
        let w = self.ctx.app.as_ref().and_then(|app| {
            use tauri::Manager as _;
            app.get_webview_window(&crate::wins::label(win))
        });
        let Some(_w) = w else { return Err(l("en103.main.agentBridge.requesterClosed")) };
        #[cfg(windows)]
        {
            let shot = super::chart_capture::grab_window(&_w, None, false, true).await?;
            use base64::Engine as _;
            Ok(Some(json!({"png": base64::engine::general_purpose::STANDARD.encode(&shot.png), "width": shot.width, "height": shot.height})))
        }
        #[cfg(not(windows))]
        Err("capturePage: not supported".into())
    }

    /// `webContents.executeJavaScript(code)` through the shim (like wins::eval, longer limit).
    async fn eval(&self, win: u64, code: String) -> Result<Option<Value>, String> {
        use std::sync::atomic::Ordering as O;
        let Some(h) = self.ctx.app.as_ref().and_then(crate::host::host) else { return Err(l("en103.main.agentBridge.mainClosed")) };
        let w = {
            use tauri::Manager as _;
            h.app.get_webview_window(&crate::wins::label(win))
        };
        let Some(w) = w else { return Err(l("en103.main.agentBridge.requesterClosed")) };
        let id = h.next_eval.fetch_add(1, O::SeqCst);
        let (tx, rx) = tokio::sync::oneshot::channel();
        h.evals.lock().unwrap().insert(id, crate::host::EvalWait { label: w.label().to_string(), tx });
        let js = format!(
            "(window.__pennyEval?window.__pennyEval({id},{code}):window.__TAURI_INTERNALS__&&window.__TAURI_INTERNALS__.invoke('penny_eval_result',{{id:{id},ok:false,error:{{message:'shim not loaded in this page'}}}}))",
            code = serde_json::to_string(&code).unwrap()
        );
        if let Err(e) = w.eval(js) {
            h.evals.lock().unwrap().remove(&id);
            return Err(e.to_string());
        }
        match tokio::time::timeout(Duration::from_secs(600), rx).await {
            Ok(Ok(Ok(v))) => Ok(serde_json::from_str::<Value>(&v).ok().and_then(|v| from_tagged(&v))),
            Ok(Ok(Err(e))) => Err(js_str(e.get("message"))),
            Ok(Err(_)) => Err(l("en103.main.agentBridge.requesterClosed")),
            Err(_) => {
                h.evals.lock().unwrap().remove(&id);
                Err("executeJavaScript timeout".into())
            }
        }
    }

    // ---------------------------------------------------------------- relay server
    async fn serve(self: Arc<Self>) {
        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else { return };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        let info = js_json(&json!({"port": port, "token": self.token, "pid": std::process::id()}), None);
        let mut tmp = self.bridge_file.as_os_str().to_owned();
        tmp.push(".tmp");
        if std::fs::write(&tmp, info).is_ok() {
            let _ = std::fs::rename(&tmp, &self.bridge_file);
        }
        loop {
            let Ok((sock, _)) = listener.accept().await else { continue };
            let s = self.clone();
            spawn_task(async move { s.connection(sock).await });
        }
    }

    async fn connection(self: Arc<Self>, mut sock: tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt as _;
        // the request must arrive within this time (the tool itself may take longer): an unfinished one kept its socket forever
        let until = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut buf = Vec::new();
        let split = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if buf.len() > 65536 {
                return;
            }
            let mut b = [0u8; 8192];
            match tokio::time::timeout_at(until, sock.read(&mut b)).await.unwrap_or(Ok(0)) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&b[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..split]).to_string();
        let mut rest = buf[split + 4..].to_vec();
        let mut lines = head.split("\r\n");
        let first: Vec<&str> = lines.next().unwrap_or("").split(' ').collect();
        let mut headers: Vec<(String, String)> = vec![];
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
        let header = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let reply = |status: u16, body: Value| {
            let text = js_json(&body, None);
            let reason = match status {
                200 => "OK",
                401 => "Unauthorized",
                _ => "Not Found",
            };
            format!("HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
        };
        if first.first() != Some(&"POST") || first.get(1) != Some(&"/tool") {
            return write_close(&mut sock, reply(404, json!({"ok": false, "error": "not found"}))).await;
        }
        let auth = header("authorization").unwrap_or_default();
        let expected = format!("Bearer {}", self.token);
        let ok = auth.len() == expected.len() && {
            use subtle::ConstantTimeEq as _;
            bool::from(auth.as_bytes().ct_eq(expected.as_bytes()))
        };
        if !ok {
            return write_close(&mut sock, reply(401, json!({"ok": false, "error": l("en103.main.agentBridge.authFailed")}))).await;
        }
        // body: Content-Length or chunked; more than 100000 UTF-16 units drops the connection (req.destroy())
        let chunked = header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let len = header("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        let mut body = vec![];
        if chunked {
            loop {
                while !rest.windows(2).any(|w| w == b"\r\n") {
                    let mut b = [0u8; 8192];
                    match tokio::time::timeout_at(until, sock.read(&mut b)).await.unwrap_or(Ok(0)) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => rest.extend_from_slice(&b[..n]),
                    }
                }
                let i = rest.windows(2).position(|w| w == b"\r\n").unwrap();
                let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..i]).split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
                rest.drain(..i + 2);
                if size == 0 {
                    break;
                }
                if size > 300_000 {
                    return;
                }
                while rest.len() < size + 2 {
                    let mut b = [0u8; 8192];
                    match tokio::time::timeout_at(until, sock.read(&mut b)).await.unwrap_or(Ok(0)) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => rest.extend_from_slice(&b[..n]),
                    }
                }
                body.extend_from_slice(&rest[..size]);
                rest.drain(..size + 2);
                if body.len() > 300_000 {
                    return;
                }
            }
        } else {
            if len > 300_000 {
                return;
            }
            while rest.len() < len {
                let mut b = [0u8; 8192];
                match tokio::time::timeout_at(until, sock.read(&mut b)).await.unwrap_or(Ok(0)) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => rest.extend_from_slice(&b[..n]),
                }
            }
            rest.truncate(len);
            body = rest;
        }
        let text = String::from_utf8_lossy(&body).to_string();
        if crate::jsutil::len16(&text) > 100000 {
            return;
        }
        let window = header("x-openalgo-window").map(Value::String);
        let result: Result<Option<Value>, String> = async {
            let parsed: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            if parsed.is_null() {
                return Err("Cannot destructure property 'name' of 'JSON.parse(...)' as it is null.".into());
            }
            let name = parsed.get("name");
            let known = name.and_then(|n| n.as_str()).filter(|n| relay_tool(n));
            let Some(name) = known else { return Err(format!("{}{}", l("en103.main.agentBridge.unknownTool"), js_str(name))) };
            self.run_tool(name, parsed.get("args").cloned().unwrap_or(Value::Null), window).await
        }
        .await;
        let body = match result {
            Ok(Some(d)) => json!({"ok": true, "data": d}),
            Ok(None) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": e}),
        };
        write_close(&mut sock, reply(200, body)).await
    }

    #[allow(dead_code)] // called through `shutdown()` below once main.rs wires will-quit
    /// will-quit: cancel every run, remove `agent-bridge.json` if it is still ours.
    pub fn shutdown(&self) {
        let ids: Vec<String> = self.runs.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.cancel(&json!(id));
        }
        if let Ok(v) = std::fs::read_to_string(&self.bridge_file).map(|t| serde_json::from_str::<Value>(&t).unwrap_or(Value::Null)) {
            if v.get("token").and_then(|x| x.as_str()) == Some(self.token.as_str()) {
                let _ = std::fs::remove_file(&self.bridge_file);
            }
        }
    }

    // ---------------------------------------------------------------- CLI discovery
    async fn find_claude(&self) -> Option<String> {
        let mut c: Vec<String> = vec![
            env_dir("APPDATA").join("npm").join("node_modules").join("@anthropic-ai").join("claude-code").join("bin").join("claude.exe").to_string_lossy().into(),
            home().join(".local").join("bin").join("claude.exe").to_string_lossy().into(),
        ];
        for p in where_exe("claude").await {
            let low = p.to_ascii_lowercase();
            if low.ends_with(".exe") {
                c.insert(0, p);
            } else if low.ends_with(".cmd") {
                let d = Path::new(&p).parent().map(|d| d.to_path_buf()).unwrap_or_default();
                c.push(d.join("node_modules").join("@anthropic-ai").join("claude-code").join("bin").join("claude.exe").to_string_lossy().into());
            }
        }
        c.into_iter().find(|p| is_file(Path::new(p)))
    }
    async fn find_codex(&self) -> Option<String> {
        let mut found: Vec<String> = where_exe("codex").await.into_iter().filter(|p| p.to_ascii_lowercase().ends_with(".exe")).collect();
        let root = env_dir("LOCALAPPDATA").join("OpenAI").join("Codex").join("bin");
        if let Ok(rd) = std::fs::read_dir(&root) {
            let mut v: Vec<(PathBuf, std::time::SystemTime)> = rd
                .flatten()
                .map(|e| root.join(e.file_name()).join("codex.exe"))
                .filter(|p| is_file(p))
                .map(|p| {
                    let m = std::fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                    (p, m)
                })
                .collect();
            v.sort_by(|a, b| b.1.cmp(&a.1));
            found.extend(v.into_iter().map(|(p, _)| p.to_string_lossy().to_string()));
        }
        found.into_iter().find(|p| is_file(Path::new(p)))
    }
    async fn find_grok(&self) -> Option<String> {
        let bin = home().join(".grok").join("bin");
        if let Some(p) = [bin.join("grok.exe"), bin.join("grok-build.exe")].into_iter().find(|p| is_file(p)) {
            return Some(p.to_string_lossy().into());
        }
        where_exe("grok").await.into_iter().find(|p| p.to_ascii_lowercase().ends_with(".exe") && is_file(Path::new(p)))
    }

    fn grok_cli_env(&self) -> EnvSpec {
        let mut e = EnvSpec::cli();
        let key_re = rx(r"(?i)^(XAI|GROK)_API_KEY$");
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy().to_string();
            if key_re.is_match(&k) {
                e.remove.push(k);
            }
        }
        for vendor in ["CLAUDE", "CURSOR"] {
            for feature in ["MCPS", "HOOKS", "SKILLS", "RULES", "AGENTS"] {
                e.set.push((format!("GROK_{vendor}_{feature}_ENABLED"), "0".into()));
            }
        }
        e.with("GROK_MEMORY", "0").with("GROK_GOAL", "0").with("GROK_WRITE_FILE", "0")
    }

    async fn grok_cli_status(&self) -> Value {
        let Some(exe) = self.find_grok().await else { return json!({"state": "missing"}) };
        let r = run(&exe, &["--no-auto-update", "models"], 8000, Some(&self.workspace), Some(&self.grok_cli_env())).await;
        let message = format!("{}\n{}", r.err, r.out);
        if rx(r"(?i)no auth credentials|not logged in|login required|sign in to grok|unauthenticated").is_match(&message) {
            return json!({"state": "signedOut"});
        }
        let ready = r.code == 0 && rx(r"(?i)default model:").is_match(&r.out) && !rx(r"(?i)failed to fetch models").is_match(&r.err);
        json!({"state": if ready { "ready" } else { "unknown" }})
    }

    fn codex_config(&self) -> String {
        std::fs::read_to_string(self.codex_home.join("config.toml")).unwrap_or_default()
    }
    fn configured(&self) -> Value {
        self.settings.effective(&Value::Object(super::ai_settings::read_codex_defaults(&self.codex_config())))
    }
    /// The user's own Codex MCP servers are approved too (`codex exec` cannot ask).
    fn user_mcp_approval(&self) -> Vec<String> {
        let text = self.codex_config();
        let re = rx(r"^\[mcp_servers\.([A-Za-z0-9_-]+)\]");
        let mut names: Vec<String> = vec![];
        for at in line_starts(&text) {
            if let Some(c) = re.captures(&text[at..]) {
                let end = at + c.get(0).unwrap().end();
                if ws_then_eol(&text, end) && !names.contains(&c[1].to_string()) {
                    names.push(c[1].to_string());
                }
            }
        }
        names
            .into_iter()
            .filter(|n| n != "openalgo-rust")
            .flat_map(|n| ["-c".to_string(), format!("mcp_servers.{n}.default_tools_approval_mode=\"approve\"")])
            .collect()
    }

    async fn codex_auth(&self, exe: Option<&str>, refresh: bool) -> Value {
        let Some(exe) = exe else { return json!({"state": "missing", "label": l("en103.main.agentBridge.codexMissing")}) };
        if !refresh {
            if let Some((at, v)) = self.auth_cache.lock().unwrap().clone() {
                if at.elapsed() < Duration::from_secs(60) {
                    return v;
                }
            }
        }
        let r = run(exe, &["login", "status"], 10000, None, None).await;
        let message = format!("{}\n{}", r.out, r.err);
        let value = if r.code == 0 && rx(r"(?i)logged in|authenticated").is_match(&message) {
            json!({"state": "authenticated", "label": l(if rx(r"(?i)chatgpt").is_match(&message) { "en103.main.agentBridge.chatgptLogin" } else { "en103.main.agentBridge.apiLogin" })})
        } else if rx(r"(?i)not logged|log in|login required").is_match(&message) {
            json!({"state": "signedOut", "label": l("en103.main.agentBridge.loginNeeded")})
        } else {
            json!({"state": "unknown", "label": l("en103.main.agentBridge.loginUnknown")})
        };
        *self.auth_cache.lock().unwrap() = Some((Instant::now(), value.clone()));
        value
    }

    // ---------------------------------------------------------------- status
    async fn current(&self, mut data: Value) -> Value {
        data["settings"] = self.settings.get();
        data["configured"] = self.configured();
        data["grok"] = self.grok.status();
        data["orderAccess"] = self.order_access().await;
        data
    }
    pub async fn status(&self, refresh: bool) -> Value {
        let fresh = |since: Option<Instant>| {
            self.status_cache.lock().unwrap().clone().filter(|(at, _)| at.elapsed() < Duration::from_secs(15) && since.is_none_or(|s| *at >= s)).map(|(_, d)| d)
        };
        if !refresh {
            if let Some(d) = fresh(None) {
                return self.current(d).await;
            }
        }
        let asked = Instant::now();
        let _g = self.status_lock.lock().await;
        // `if(statusPending)return current(await statusPending)`: a status collected while we waited is used as is
        if let Some(d) = fresh(Some(asked)) {
            return self.current(d).await;
        }
        let data = self.collect_status(refresh).await;
        *self.status_cache.lock().unwrap() = Some((Instant::now(), data.clone()));
        self.current(data).await
    }

    async fn collect_status(&self, refresh: bool) -> Value {
        let (claude, codex, grok_cli) = tokio::join!(self.find_claude(), self.find_codex(), self.grok_cli_status());
        let opt_run = |exe: Option<String>, args: &'static [&'static str]| async move {
            match exe {
                Some(e) => Some(run(&e, args, 10000, None, None).await),
                None => None,
            }
        };
        let (claude_info, auth, codex_info, claude_login) = tokio::join!(
            opt_run(claude.clone(), &["mcp", "get", "openalgo-rust"]),
            self.codex_auth(codex.as_deref(), refresh),
            opt_run(codex.clone(), &["mcp", "get", "openalgo-rust", "--json"]),
            opt_run(claude.clone(), &["auth", "status"])
        );
        let mut claude_auth = if claude.is_some() {
            json!({"state": "unknown", "label": l("en103.main.agentBridge.loginCheck")})
        } else {
            json!({"state": "missing", "label": l("en103.main.agentBridge.notInstalled")})
        };
        if let Some(r) = claude_login.as_ref().and_then(|r| serde_json::from_str::<Value>(&r.out).ok()).filter(|v| !v.is_null()) {
            claude_auth = if truthy(r.get("loggedIn")) {
                json!({"state": "authenticated", "label": l("en103.main.agentBridge.loggedIn")})
            } else {
                json!({"state": "signedOut", "label": l("en103.main.agentBridge.loginNeeded")})
            };
        }
        let registered: Value = codex_info.as_ref().and_then(|r| serde_json::from_str(&r.out).ok()).unwrap_or(Value::Null);
        let transport = registered.get("transport");
        let codex_mcp = codex_info.as_ref().is_some_and(|r| r.code == 0) && truthy(transport) && registered.get("enabled") != Some(&json!(false));
        let same_path = |a: Option<&Value>, b: &str| truthy(a) && resolve_path(&js_str(a)).to_lowercase() == resolve_path(b).to_lowercase();
        let bridge_file = self.bridge_file.to_string_lossy().to_string();
        let has_arg = transport.and_then(|t| t.get("args")).and_then(|a| a.as_array()).is_some_and(|a| a.iter().any(|x| x == MCP_ARG));
        let bridge_matches = codex_mcp
            && same_path(transport.and_then(|t| t.get("env")).and_then(|e| e.get("OPENALGO_BRIDGE_FILE")), &bridge_file)
            && same_path(transport.and_then(|t| t.get("command")), &self.mcp_command)
            && has_arg;
        let claude_matches = claude_info.as_ref().is_some_and(|r| {
            let out = r.out.to_lowercase();
            r.code == 0 && out.contains(&resolve_path(&self.mcp_command).to_lowercase()) && out.contains(MCP_ARG)
        });
        // 4.0.9: every account of both CLIs; the AI tab's readiness follows the account it runs with
        let (claude_accounts, codex_accounts) = tokio::join!(self.engine_accounts("claude", claude.as_deref()), self.engine_accounts("codex", codex.as_deref()));
        let mut auth = auth;
        let pick = |list: &Value| list.as_array().and_then(|a| a.iter().find(|x| x["active"] == json!(true) && x["id"] == ACCOUNT_EXTRA)).map(|x| js_str(x.get("state")));
        if let Some(st) = pick(&claude_accounts) {
            claude_auth = json!({"state": st, "label": l(if st == "authenticated" { "en103.main.agentBridge.loggedIn" } else { "en103.main.agentBridge.loginNeeded" })});
        }
        if let Some(st) = pick(&codex_accounts) {
            auth = json!({"state": st, "label": l(if st == "authenticated" { "en103.main.agentBridge.chatgptLogin" } else { "en103.main.agentBridge.loginNeeded" })});
        }
        let configured = self.configured();
        let oc = self.opencode.catalog(refresh).await;
        json!({
            "opencode": oc.exe, "opencodeMcp": oc.exe.is_some(), "opencodeModels": oc.models.len(),
            "museFreeAvailable": oc.models.iter().any(|m| m["id"] == super::opencode_engine::MUSE && m["free"] == json!(true)),
            "opencodeError": oc.error, "grok": self.grok.status(), "grokCli": grok_cli, "claude": claude, "claudeAuth": claude_auth,
            "codex": codex, "claudeMcp": claude_matches, "codexMcp": codex_mcp, "bridgeMatches": bridge_matches, "codexAuth": auth,
            "settings": self.settings.get(), "configured": configured, "mcpCommand": self.mcp_command, "mcpScript": self.mcp_script(),
            "bridgeFile": bridge_file, "connectionMethod": l("ai.connectionMethod"), "orderAccess": Value::Null,
            "accounts": {"claude": claude_accounts, "codex": codex_accounts},
        })
    }

    // ---------------------------------------------------------------- register
    /// 4.0.9: 옵션 › AI "연결 해제": takes the openalgo-rust MCP registration out of the Claude Code / Codex CLI config again.
    pub async fn unregister_engine(&self, engine: Option<&Value>, account: &str) -> Result<Value, String> {
        let engine_s = engine.and_then(|e| e.as_str()).unwrap_or("");
        let (exe, args): (Option<String>, &[&str]) = match engine_s {
            "claude" => (self.find_claude().await, &["mcp", "remove", "--scope", "user", "openalgo-rust"]),
            "codex" => (self.find_codex().await, &["mcp", "remove", "openalgo-rust"]),
            _ => return Err(format!("unknown engine {engine_s}")),
        };
        let Some(exe) = exe else { return Err(l(if engine_s == "claude" { "en103.main.agentBridge.claudeCliMissingInstall" } else { "en103.main.agentBridge.codexCliMissing" })) };
        let spec = self.account_spec(engine_s, account);
        let r = run(&exe, args, 30000, None, spec.as_ref()).await;
        *self.status_cache.lock().unwrap() = None;
        Ok(json!({"engine": engine_s, "removed": r.code == 0, "output": super::ui_common::js_trim(if r.err.is_empty() { &r.out } else { &r.err })}))
    }
    pub async fn register_engine(&self, engine: Option<&Value>, account: &str) -> Result<Value, String> {
        let engine_s = engine.and_then(|e| e.as_str()).unwrap_or("");
        let spec = self.account_spec(engine_s, account);
        *self.status_cache.lock().unwrap() = None;
        let env_args = |flag: &str| -> Vec<String> { self.mcp_env().into_iter().flat_map(|(k, v)| [flag.to_string(), format!("{k}={v}")]).collect() };
        match engine_s {
            "opencode" => {
                let c = self.opencode.catalog(true).await;
                if c.exe.is_none() {
                    return Err(c.error.unwrap_or_default());
                }
                Ok(json!({"engine": engine_s, "output": l("en103.main.agentBridge.opencodeReuse")}))
            }
            "claude" => {
                let Some(exe) = self.find_claude().await else { return Err(l("en103.main.agentBridge.claudeCliMissingInstall")) };
                run(&exe, &["mcp", "remove", "--scope", "user", "openalgo-rust"], 30000, None, spec.as_ref()).await;
                let mut args: Vec<String> = ["mcp", "add", "--scope", "user", "openalgo-rust"].iter().map(|s| s.to_string()).collect();
                args.extend(env_args("-e"));
                args.extend(["--".to_string(), self.mcp_command.clone(), self.mcp_script()]);
                let argv: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                let r = run(&exe, &argv, 30000, None, spec.as_ref()).await;
                if r.code != 0 {
                    let m = if r.err.is_empty() { &r.out } else { &r.err };
                    let m = super::ui_common::js_trim(m);
                    return Err(if m.is_empty() { l("en103.main.agentBridge.claudeMcpFail") } else { m.to_string() });
                }
                // the CLI has its own sign-in: when it is signed out, open `claude auth login` in a console window
                let st = run(&exe, &["auth", "status"], 10000, None, spec.as_ref()).await;
                let logged_in = serde_json::from_str::<Value>(&st.out).ok().is_some_and(|v| truthy(v.get("loggedIn")));
                if !logged_in && cfg!(windows) {
                    self.login_window(&exe, &["auth", "login"], engine_s, account)?;
                    return Ok(json!({"engine": engine_s, "login": true, "output": t("main.agentBridge.claudeLoginOpened", &[])}));
                }
                Ok(json!({"engine": engine_s, "output": super::ui_common::js_trim(&r.out)}))
            }
            "codex" => {
                let Some(exe) = self.find_codex().await else { return Err(l("en103.main.agentBridge.codexCliMissing")) };
                run(&exe, &["mcp", "remove", "openalgo-rust"], 30000, None, spec.as_ref()).await;
                let mut args: Vec<String> = ["mcp", "add", "openalgo-rust"].iter().map(|s| s.to_string()).collect();
                args.extend(env_args("--env"));
                args.extend(["--".to_string(), self.mcp_command.clone(), self.mcp_script()]);
                let argv: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                let r = run(&exe, &argv, 30000, None, spec.as_ref()).await;
                if r.code != 0 {
                    let m = if r.err.is_empty() { &r.out } else { &r.err };
                    let m = super::ui_common::js_trim(m);
                    return Err(if m.is_empty() { l("en103.main.agentBridge.codexMcpFail") } else { m.to_string() });
                }
                // only this MCP server is auto-approved; orders stay gated by the app option, caps and a native confirmation
                let file = self.account_home("codex", account).join("config.toml");
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                let head = line_starts(&text).into_iter().find(|&at| {
                    let tag = "[mcp_servers.openalgo-rust]";
                    text[at..].starts_with(tag) && ws_then_eol(&text, at + tag.len())
                });
                if let Some(head) = head {
                    let after = &text[head + 1..];
                    let next = line_starts(after).into_iter().find(|&p| after[p..].starts_with('[') && !after[p..].starts_with("[mcp_servers.openalgo-rust."));
                    let end = next.map(|n| head + 1 + n).unwrap_or(text.len());
                    let section = &text[head..end];
                    if !section.contains("default_tools_approval_mode") {
                        let line = section.find('\n').map(|i| i + 1).unwrap_or(0);
                        let out = format!("{}default_tools_approval_mode = \"approve\"\n{}", &text[..head + line], &text[head + line..]);
                        std::fs::write(&file, out).map_err(|e| e.to_string())?;
                    }
                }
                Ok(json!({"engine": engine_s, "output": super::ui_common::js_trim(&r.out)}))
            }
            _ => Err(l("en103.main.agentBridge.unknownEngine")),
        }
    }

    // ---------------------------------------------------------------- runs
    fn emit(&self, sink: Sink, run_id: &str, ty: &str, text: Option<Value>) {
        // an undefined text is dropped like codec.encode does on the sidecar path
        let mut ev = json!({"runId": run_id, "type": ty});
        if let Some(t) = text {
            ev["text"] = crate::ipc::wrap(t);
        }
        match sink {
            Sink::Window(w) => self.ctx.emit(w, "ai:event", vec![ev]),
            Sink::Sidecar => {
                // a run started by the Rust trading-agents engine takes its events here; others go back to the sidecar
                if crate::mods::trading_agents::deliver_ai_event(&ev) {
                    return;
                }
                if let Some(tx) = self.relay_tx.lock().unwrap().as_ref() {
                    let _ = tx.send(ev);
                }
            }
        }
    }

    /// Attachments arrive as base64; they are written under the AI workspace for this run and removed afterwards.
    fn save_attachments(&self, run_id: &str, list: Option<&Value>) -> Result<(Vec<Att>, String), String> {
        let Some(list) = list.filter(|v| !v.is_null()) else { return Ok((vec![], String::new())) };
        let Some(list) = list.as_array().filter(|a| a.len() <= MAX_ATTACH) else {
            return Err(t("en103.main.agentBridge.maxAttach", &[("max", MAX_ATTACH.to_string())]));
        };
        let dir = self.workspace.join("attachments").join(rx(r"(?i)[^a-z0-9-]").replace_all(run_id, "").to_string());
        let text_ext = rx(r"(?i)\.(txt|md|csv|tsv|json|log|pine|js|mjs|cjs|ts|py|html?|css|xml|ya?ml|ini|toml|sql)$");
        let img_ext = rx(r"(?i)\.(png|jpe?g|gif|webp|bmp)$");
        let mut files: Vec<Att> = vec![];
        let res: Result<(), String> = (|| {
            for (i, a) in list.iter().enumerate() {
                let Some(data) = a.get("data").and_then(|d| d.as_str()) else { return Err(l("en103.main.agentBridge.attachCheck")) };
                let buf = super::ui_common::from_b64(data);
                if buf.is_empty() || buf.len() > MAX_ATTACH_BYTES {
                    return Err(l("en103.main.agentBridge.attachSize"));
                }
                let raw_name = if truthy(a.get("name")) { js_str(a.get("name")) } else { "file".into() };
                let n1 = rx(r#"[\\/:*?"<>|\x00-\x1f]"#).replace_all(&raw_name, "_").to_string();
                let n2 = rx(r"^\.+").replace(&n1, "").to_string();
                let name = Some(tail16(&n2, 80)).filter(|s| !s.is_empty()).unwrap_or_else(|| "file".into());
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let file = dir.join(format!("{}-{name}", i + 1));
                std::fs::write(&file, &buf).map_err(|e| e.to_string())?;
                let mut body = buf.clone();
                let mut embedded: Vec<String> = vec![];
                if rx(r"(?i)\.(html?|svg|md)$").is_match(&name) {
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let re = rx(r"data:image/(png|jpe?g|gif|webp);base64,([A-Za-z0-9+/=]{200,})");
                    let mut out = String::new();
                    let mut last = 0;
                    for c in re.captures_iter(&text) {
                        let m = c.get(0).unwrap();
                        let f = dir.join(format!("{}-{name}-내장이미지{}.{}", i + 1, embedded.len() + 1, &c[1]));
                        std::fs::write(&f, super::ui_common::from_b64(&c[2])).map_err(|e| e.to_string())?;
                        let fs_ = f.to_string_lossy().to_string();
                        out.push_str(&text[last..m.start()]);
                        out.push_str(&format!("[내장 이미지 파일: {fs_}]"));
                        last = m.end();
                        embedded.push(fs_);
                    }
                    if !embedded.is_empty() {
                        out.push_str(&text[last..]);
                        body = out.into_bytes();
                        std::fs::write(&file, &body).map_err(|e| e.to_string())?;
                    }
                }
                for f in &embedded {
                    let base = Path::new(f).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    files.push(Att { file: f.clone(), name: base, earlier: false, image: true, text: String::new() });
                }
                // a zip is opened next to it and each file inside is attached as well
                if rx(r"(?i)\.zip$").is_match(&name) {
                    let stem = rx(r"(?i)\.zip$").replace(&name, "").to_string();
                    let inside = super::attach_unzip::unzip(&buf, &dir.join(format!("{}-{stem}-풀림", i + 1)))?;
                    for f in inside.iter().take(300) {
                        let fname = js_str(f.get("name"));
                        let ffile = js_str(f.get("file"));
                        let text = if text_ext.is_match(&fname) {
                            crate::jsutil::slice16(&String::from_utf8_lossy(&std::fs::read(&ffile).map_err(|e| e.to_string())?), 100000)
                        } else {
                            String::new()
                        };
                        files.push(Att { file: ffile, name: format!("{name}/{fname}"), earlier: false, image: img_ext.is_match(&fname), text });
                    }
                    continue;
                }
                let ty = if truthy(a.get("type")) { js_str(a.get("type")) } else { String::new() };
                let text = if ty.starts_with("text/") || text_ext.is_match(&name) { crate::jsutil::slice16(&String::from_utf8_lossy(&body), 100000) } else { String::new() };
                files.push(Att {
                    file: file.to_string_lossy().into(),
                    earlier: a.get("earlier") == Some(&json!(true)),
                    image: ty.starts_with("image/") || img_ext.is_match(&name),
                    name,
                    text,
                });
            }
            Ok(())
        })();
        if let Err(e) = res {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        Ok((files, dir.to_string_lossy().into()))
    }

    fn attach_note(files: &[Att]) -> String {
        let fresh: Vec<&Att> = files.iter().filter(|f| !f.earlier).collect();
        let mut s = if fresh.is_empty() {
            String::new()
        } else {
            format!(
                "\n\n[사용자 첨부 파일 - 아래는 질문과 함께 보낸 자료의 복사본입니다. 원래 위치(다운로드 폴더 등)는 읽을 수 없으니 아래 경로만 Read 도구로 여세요. 사용자 질문에 적힌 원본 경로는 무시하세요. PDF는 읽을 수 없으면 읽지 못했다고 말하세요]\n{}",
                fresh.iter().map(|f| f.file.as_str()).collect::<Vec<_>>().join("\n")
            )
        };
        let earlier: Vec<&str> = files.iter().filter(|f| f.earlier).map(|f| f.file.as_str()).collect();
        if !earlier.is_empty() {
            s.push_str("\n\n[앞서 이 대화에서 보낸 첨부 - 이전 질문에 붙였던 이미지를 다시 넣었습니다. 사용자가 \"아까 보낸 이미지\", \"그 스크린샷\"을 말하면 이것입니다. Read 도구로 여세요]\n");
            s.push_str(&earlier.join("\n"));
        }
        s
    }

    /// `start(sender, {engine, prompt, runId, model, effort, attachments})`
    pub async fn start(self: &Arc<Self>, win: u64, p: Value, sink: Sink) -> Result<Value, String> {
        let get = |k: &str| p.as_object().and_then(|o| o.get(k)).cloned();
        let run_id = get("runId").and_then(|v| v.as_str().map(String::from));
        let Some(run_id) = run_id.filter(|r| rx(r"(?i)^[a-z0-9-]{1,80}$").is_match(r) && !self.runs.lock().unwrap().contains_key(r)) else {
            return Err(l("en103.main.agentBridge.runCheck"));
        };
        let prompt = get("prompt").and_then(|v| v.as_str().map(String::from));
        let Some(prompt) = prompt.filter(|p| !super::ui_common::js_trim(p).is_empty() && crate::jsutil::len16(p) <= 200000) else {
            return Err(l("en103.main.agentBridge.enterQuestion"));
        };
        let job = Arc::new(Job::default());
        self.runs.lock().unwrap().insert(run_id.clone(), job.clone());
        let mut attach_dir = String::new();
        let r = self.start_inner(win, &get, run_id.clone(), prompt, sink, job, &mut attach_dir).await;
        if r.is_err() {
            self.runs.lock().unwrap().remove(&run_id);
            if !attach_dir.is_empty() {
                let d = attach_dir.clone();
                std::thread::spawn(move || {
                    let _ = std::fs::remove_dir_all(d);
                });
            }
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_inner(
        self: &Arc<Self>,
        win: u64,
        get: &(dyn Fn(&str) -> Option<Value> + Sync),
        run_id: String,
        mut prompt: String,
        sink: Sink,
        job: Arc<Job>,
        attach_dir: &mut String,
    ) -> Result<Value, String> {
        let engine = get("engine");
        let engine_s = engine.as_ref().and_then(|e| e.as_str()).unwrap_or("").to_string();
        let engine_s = engine_s.as_str();
        let mut saved = self.settings.get();
        let model = get("model");
        let pick = model.as_ref().and_then(|m| m.as_str()).filter(|m| rx(r"^[A-Za-z0-9._:/@-]{1,120}$").is_match(m)).unwrap_or("").to_string();
        if !pick.is_empty() {
            if let Some(k) = match engine_s { "opencode" => Some("opencodeModel"), "claude" => Some("claudeModel"), "grok" => Some("grokModel"), _ => None } {
                saved[k] = json!(pick);
            }
        }
        let level = get("effort").and_then(|e| e.as_str().map(String::from)).filter(|e| rx(r"^(minimal|low|medium|high|xhigh|max)$").is_match(e)).unwrap_or_default();
        if !level.is_empty() {
            if let Some(k) = match engine_s { "opencode" => Some("opencodeVariant"), "claude" => Some("claudeReasoning"), "grok" => Some("grokReasoning"), _ => None } {
                saved[k] = json!(level);
            }
        }
        let mut active_env: Vec<(String, String)> = self.mcp_env();
        active_env.push(("OPENALGO_TARGET_WINDOW".into(), win.to_string()));
        let emit = {
            let b = self.clone();
            let job = job.clone();
            let run_id = run_id.clone();
            move |ty: &str, text: Option<Value>| {
                if ty == "error" && job.spawned.load(Ordering::SeqCst) {
                    job.reported.store(true, Ordering::SeqCst);
                }
                b.emit(sink, &run_id, ty, text);
            }
        };
        let cancelled_err = || l("en103.main.agentBridge.cancelled");

        let attachments = get("attachments");
        let (attached, dir) = self.save_attachments(&run_id, attachments.as_ref())?;
        *attach_dir = dir;
        if engine_s == "grok" || engine_s == "grok-cli" {
            let inline: Vec<&Att> = attached.iter().filter(|f| !f.text.is_empty()).collect();
            let skipped: Vec<&Att> = attached.iter().filter(|f| f.text.is_empty()).collect();
            if !inline.is_empty() || !skipped.is_empty() {
                prompt.push_str("\n\n[사용자 첨부]\n");
                prompt.push_str(&inline.iter().map(|f| format!("--- {} ---\n{}", f.name, f.text)).collect::<Vec<_>>().join("\n\n"));
                if !skipped.is_empty() {
                    prompt.push_str(&format!(
                        "\n(Grok 연결은 이미지·바이너리 첨부를 읽지 못해 제외됨: {})",
                        skipped.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                }
            }
            if engine_s == "grok" && !attach_dir.is_empty() {
                let d = attach_dir.clone();
                std::thread::spawn(move || {
                    let _ = std::fs::remove_dir_all(d);
                });
            }
        } else {
            prompt.push_str(&Self::attach_note(&attached));
        }

        if engine_s == "grok" {
            let key = self.grok.key();
            if key.is_empty() {
                return Err(l("en103.main.agentBridge.xaiKey"));
            }
            let gjob = Arc::new(Job::default());
            self.runs.lock().unwrap().insert(run_id.clone(), gjob.clone());
            let reasoning = saved.get("grokReasoning").filter(|v| truthy(Some(v))).map(|v| js_str(Some(v)));
            emit("meta", Some(json!(t("en103.main.agentBridge.grokMeta", &[("reasoning", reasoning.clone().unwrap_or_else(|| l("en103.main.agentBridge.grokDefault")))]))));
            let b = self.clone();
            let url = if self.test { std::env::var("PENNY_S10_XAI_URL").unwrap_or_else(|_| super::grok_engine::URL.into()) } else { super::grok_engine::URL.into() };
            let emit2 = emit.clone();
            let run_id2 = run_id.clone();
            spawn_task(async move {
                let bt = b.clone();
                let e3 = emit2.clone();
                let r = super::grok_engine::run(super::grok_engine::Run {
                    key,
                    prompt,
                    reasoning: reasoning.unwrap_or_default(),
                    tools: super::mcp_server::tools(),
                    call_tool: Box::new(move |name, args| {
                        let bt = bt.clone();
                        Box::pin(async move { bt.run_tool(&name, args, Some(json!(win))).await })
                    }),
                    emit: Box::new(move |ty, v| e3(ty, Some(v))),
                    signal: gjob.abort.clone(),
                    url,
                })
                .await;
                let cancelled = gjob.cancelled.load(Ordering::SeqCst);
                if let Err(e) = r {
                    if !cancelled {
                        emit2("error", Some(json!(e)));
                    }
                }
                b.runs.lock().unwrap().remove(&run_id2);
                emit2("done", Some(json!(if cancelled { l("en103.main.agentBridge.cancelled") } else { String::new() })));
            });
            return Ok(json!({"runId": run_id}));
        }

        enum Mode {
            Text,
            Opencode,
            Claude,
            Log,
        }
        let exe: String;
        let args: Vec<String>;
        let env: EnvSpec;
        let mode: Mode;
        let stdin_text: String;
        let out_file: Option<PathBuf>;
        let ws = self.workspace.to_string_lossy().to_string();
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        if engine_s == "grok-cli" {
            let Some(e) = self.find_grok().await else { return Err(l("en103.main.agentBridge.grokCliInstall")) };
            if job.cancelled.load(Ordering::SeqCst) {
                return Err(cancelled_err());
            }
            if attach_dir.is_empty() {
                *attach_dir = mkdtemp(&self.workspace.join("grok-"))?;
            }
            let prompt_file = Path::new(attach_dir.as_str()).join("penny-request.txt");
            {
                use std::io::Write as _;
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&prompt_file).map_err(|e| e.to_string())?;
                f.write_all(prompt.as_bytes()).map_err(|e| e.to_string())?;
            }
            emit("meta", Some(json!(l("en103.main.agentBridge.grokCliMeta"))));
            exe = e;
            args = s(&[
                "--no-auto-update", "--permission-mode", "dontAsk", "--sandbox", "strict", "--tools", "", "--deny", "MCPTool", "--disable-web-search", "--no-subagents",
                "--no-plan", "--max-turns", "1", "--output-format", "plain", "--prompt-file",
            ])
            .into_iter()
            .chain([prompt_file.to_string_lossy().to_string()])
            .collect();
            env = self.grok_cli_env();
            mode = Mode::Text;
            stdin_text = String::new();
            out_file = None;
        } else if engine_s == "opencode" {
            let (cat, model) = self.opencode.selection(&saved).await?;
            if job.cancelled.load(Ordering::SeqCst) {
                return Err(cancelled_err());
            }
            let envmap: Map<String, Value> = active_env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            let cfg = super::opencode_engine::config(&[self.mcp_command.clone(), self.mcp_script()], &envmap);
            emit("meta", Some(json!(format!("{} · {} · OpenCode", js_str(model.get("name")), js_str(model.get("costLabel"))))));
            env = EnvSpec::cli()
                .with("OPENCODE_ENABLE_EXA", "true")
                .with("OPENCODE_CONFIG_CONTENT", &js_json(&cfg, None))
                .with("OPENCODE_PERMISSION", &js_json(&cfg["permission"], None))
                .with("OPENCODE_AUTO_SHARE", "false")
                .with("OPENCODE_DISABLE_AUTOUPDATE", "true")
                .with("OPENCODE_DISABLE_LSP_DOWNLOAD", "true")
                .with("OPENCODE_DISABLE_CLAUDE_CODE", "true");
            let mut a = s(&["run", "--pure", "--format", "json", "--model"]);
            a.push(js_str(saved.get("opencodeModel")));
            if truthy(saved.get("opencodeVariant")) {
                a.push("--variant".into());
                a.push(js_str(saved.get("opencodeVariant")));
            }
            a.push("--dir".into());
            a.push(ws.clone());
            for f in &attached {
                a.push("-f".into());
                a.push(f.file.clone());
            }
            a.push("--title".into());
            a.push("OpenAlgo chart analysis".into());
            exe = cat.exe.unwrap_or_default();
            args = a;
            mode = Mode::Opencode;
            stdin_text = prompt.clone();
            out_file = None;
        } else if engine_s == "claude" {
            let Some(e) = self.find_claude().await else { return Err(l("en103.main.agentBridge.claudeCliMissing")) };
            let cfg = self.mcp_dir.join(format!("claude-mcp-{win}.json"));
            let envmap: Map<String, Value> = active_env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            let doc = json!({"mcpServers": {"openalgo-rust": {"command": self.mcp_command, "args": [self.mcp_script()], "env": envmap}}});
            std::fs::write(&cfg, js_json(&doc, None)).map_err(|e| e.to_string())?;
            if job.cancelled.load(Ordering::SeqCst) {
                return Err(cancelled_err());
            }
            let mut a = s(&["-p"]);
            if truthy(saved.get("claudeReasoning")) {
                a.push("--effort".into());
                a.push(js_str(saved.get("claudeReasoning")));
            }
            if truthy(saved.get("claudeModel")) {
                a.push("--model".into());
                a.push(js_str(saved.get("claudeModel")));
            }
            a.extend(s(&["--output-format", "stream-json", "--verbose", "--include-partial-messages", "--mcp-config"]));
            a.push(cfg.to_string_lossy().into());
            a.extend(s(&["--strict-mcp-config", "--allowedTools"]));
            a.extend(s(&CLAUDE_ALLOW));
            a.push("--disallowedTools".into());
            a.extend(CLAUDE_DENY.iter().map(|c| format!("Bash({c}:*)")));
            exe = e;
            args = a;
            env = match self.account_env("claude", self.active_account("claude")) {
                Some((k, v)) => EnvSpec::cli().with("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1").with(&k, &v),
                None => EnvSpec::cli().with("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
            };
            mode = Mode::Claude;
            stdin_text = prompt.clone();
            out_file = None;
        } else if engine_s == "codex" {
            let Some(e) = self.find_codex().await else { return Err(l("en103.main.agentBridge.codexCliMissing")) };
            let auth = if self.active_account("codex") == ACCOUNT_EXTRA { self.account_info("codex", ACCOUNT_EXTRA, Some(&e)).await } else { self.codex_auth(Some(&e), false).await };
            if auth["state"] == "signedOut" {
                return Err(l("en103.main.agentBridge.codexLogin"));
            }
            let mut configured = self.configured();
            if !pick.is_empty() {
                configured["model"] = json!(pick);
            }
            if !level.is_empty() {
                configured["reasoning"] = json!(level);
            }
            let mut model_args: Vec<String> = vec![];
            if truthy(configured.get("model")) {
                model_args.push("--model".into());
                model_args.push(js_str(configured.get("model")));
            }
            if truthy(configured.get("reasoning")) {
                model_args.push("-c".into());
                model_args.push(format!("model_reasoning_effort={}", js_json(&configured["reasoning"], None)));
            }
            let mshow = if truthy(configured.get("model")) { js_str(configured.get("model")) } else { l("en103.main.agentBridge.codexDefaultModel") };
            let rshow = if truthy(configured.get("reasoning")) { js_str(configured.get("reasoning")) } else { l("en103.main.agentBridge.defaultValue") };
            emit("meta", Some(json!(t("en103.main.agentBridge.settingsMeta", &[("model", mshow), ("reasoning", rshow)]))));
            let of = self.workspace.join(format!("codex-last-{}.txt", rx(r"(?i)[^a-z0-9-]").replace_all(&run_id, "")));
            let toml = |v: &str| format!("'{}'", v.replace('\'', ""));
            let envs = format!("{{{}}}", active_env.iter().map(|(k, v)| format!("{k}={}", toml(v))).collect::<Vec<_>>().join(","));
            if job.cancelled.load(Ordering::SeqCst) {
                return Err(cancelled_err());
            }
            let mut a = s(&["--search", "exec"]);
            for f in attached.iter().filter(|f| f.image) {
                a.push("-i".into());
                a.push(f.file.clone());
            }
            a.extend(s(&["--skip-git-repo-check", "--sandbox", "read-only", "--ephemeral", "--color", "never", "-C"]));
            a.push(ws.clone());
            a.push("-o".into());
            a.push(of.to_string_lossy().into());
            a.extend(model_args);
            a.push("-c".into());
            a.push(format!("mcp_servers.openalgo-rust.command={}", toml(&self.mcp_command)));
            a.push("-c".into());
            a.push(format!("mcp_servers.openalgo-rust.args=[{}]", toml(&self.mcp_script())));
            a.push("-c".into());
            a.push(format!("mcp_servers.openalgo-rust.env={envs}"));
            a.push("-c".into());
            a.push("mcp_servers.openalgo-rust.default_tools_approval_mode=\"approve\"".into());
            a.extend(self.user_mcp_approval());
            a.push("-".into());
            exe = e;
            args = a;
            env = match self.account_env("codex", self.active_account("codex")) {
                Some((k, v)) => EnvSpec::cli().with(&k, &v),
                None => EnvSpec::cli(),
            };
            mode = Mode::Log;
            stdin_text = prompt.clone();
            out_file = Some(of);
        } else {
            return Err(l("en103.main.agentBridge.unknownEngine"));
        }

        // ---- spawn and stream (runs.set(runId, child)) ----
        let mut cmd = command(&exe, &args, Some(&self.workspace), Some(&env));
        cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        job.spawned.store(true, Ordering::SeqCst);
        let spawned = cmd.spawn();
        let codex = matches!(mode, Mode::Log);
        let b = self.clone();
        let attach = attach_dir.clone();
        let emit_close = emit.clone();
        let job_c = job.clone();
        let close = move |code: Option<i64>, err: String| {
            let job = &job_c;
            b.runs.lock().unwrap().remove(&run_id);
            if !attach.is_empty() {
                let _ = std::fs::remove_dir_all(&attach);
            }
            if let Some(of) = &out_file {
                if let Ok(bytes) = std::fs::read(of) {
                    emit_close("text", Some(json!(String::from_utf8_lossy(&bytes))));
                    let _ = std::fs::remove_file(of);
                }
            }
            let cancelled = job.cancelled.load(Ordering::SeqCst);
            if let Some(code) = code.filter(|c| *c != 0) {
                if !cancelled && !job.reported.load(Ordering::SeqCst) {
                    let trimmed = super::ui_common::js_trim(&err);
                    let lines: Vec<&str> = trimmed.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
                    let tail = lines[lines.len().saturating_sub(4)..].join("\n");
                    emit_close("error", Some(json!(if tail.is_empty() { t("en103.main.agentBridge.exitCode", &[("code", code.to_string())]) } else { tail })));
                }
            }
            emit_close("done", Some(json!(if cancelled { l("en103.main.agentBridge.cancelled") } else { String::new() })));
        };
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let em = emit.clone();
                let msg = e.to_string();
                spawn_task(async move {
                    em("error", Some(json!(msg)));
                    close(None, String::new());
                });
                return Ok(json!({"runId": run_id_of(get)}));
            }
        };
        if let Some(pid) = child.id() {
            *job.pid.lock().unwrap() = Some(pid);
            if job.cancelled.load(Ordering::SeqCst) {
                kill_tree(pid);
            }
        }
        let mut stdin = child.stdin.take();
        let mut so = child.stdout.take();
        let mut se = child.stderr.take();
        let stdin_text = if engine_s == "grok-cli" { String::new() } else { stdin_text };
        spawn_task(async move {
            use tokio::io::AsyncWriteExt as _;
            if let Some(mut w) = stdin.take() {
                let _ = w.write_all(stdin_text.as_bytes()).await;
                let _ = w.shutdown().await;
            }
        });
        let emit_out = emit.clone();
        let emit_err = emit.clone();
        spawn_task(async move {
            use tokio::io::AsyncReadExt as _;
            let out_task = async {
                let Some(mut r) = so.take() else { return };
                let mut dec = Utf8Stream::default();
                let mut buf = String::new();
                let mut streamed = false;
                let mut chunk = vec![0u8; 65536];
                loop {
                    let n = match r.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let text = dec.push(&chunk[..n]);
                    if text.is_empty() {
                        continue;
                    }
                    match mode {
                        Mode::Text => emit_out("text", Some(json!(text))),
                        Mode::Log => emit_out("log", Some(json!(text))),
                        Mode::Opencode | Mode::Claude => {
                            buf.push_str(&text);
                            while let Some(i) = buf.find('\n') {
                                let line: String = buf[..i].to_string();
                                buf.drain(..=i);
                                let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
                                if matches!(mode, Mode::Opencode) {
                                    opencode_event(&m, &emit_out);
                                } else {
                                    claude_event(&m, &emit_out, &mut streamed);
                                }
                            }
                        }
                    }
                }
            };
            let err_task = async {
                let mut err = String::new();
                let Some(mut r) = se.take() else { return err };
                let mut dec = Utf8Stream::default();
                let mut chunk = vec![0u8; 65536];
                loop {
                    let n = match r.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let text = dec.push(&chunk[..n]);
                    if text.is_empty() {
                        continue;
                    }
                    err.push_str(&text);
                    if codex {
                        emit_err("log", Some(json!(text)));
                    }
                }
                err
            };
            let (_, err, st) = tokio::join!(out_task, err_task, child.wait());
            let code = st.ok().and_then(|s| s.code()).map(|c| c as u32 as i64);
            close(code, err);
        });
        Ok(json!({"runId": run_id_of(get)}))
    }

    /// `cancel(runId)`
    pub fn cancel(&self, run_id: &Value) -> Value {
        let Some(id) = run_id.as_str() else { return json!({"cancelled": false}) };
        let Some(job) = self.runs.lock().unwrap().get(id).cloned() else { return json!({"cancelled": false}) };
        job.cancelled.store(true, Ordering::SeqCst);
        match *job.pid.lock().unwrap() {
            Some(pid) => kill_tree(pid),
            None => job.abort.cancel(),
        }
        json!({"cancelled": true})
    }

    async fn models(&self, refresh: bool) -> Value {
        let oc = self.opencode.catalog(refresh).await;
        let mut models = oc.models.clone();
        let cost = l("en103.main.agentBridge.connectedAccount");
        let cache: Vec<Value> = std::fs::read_to_string(self.codex_home.join("models_cache.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("models").filter(|m| truthy(Some(m))).and_then(|m| m.as_array().cloned()))
            .unwrap_or_default();
        for m in &cache {
            let Some(slug) = m.get("slug").filter(|s| truthy(Some(s))) else { continue };
            if rx("auto-review|reserve").is_match(&js_str(Some(slug))) {
                continue;
            }
            let variants: Vec<Value> = m
                .get("supported_reasoning_levels")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| if x.is_string() { Some(x.clone()) } else { x.get("effort").cloned() }).filter(|x| truthy(Some(x))).collect())
                .unwrap_or_default();
            let name = m.get("display_name").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| slug.clone());
            models.push(json!({"engine": "codex", "id": slug, "name": name, "provider": "Codex", "free": false, "costLabel": cost, "available": true, "variants": variants}));
        }
        let configured = self.configured();
        if truthy(configured.get("model")) && !models.iter().any(|m| m["engine"] == "codex" && m["id"] == configured["model"]) {
            models.push(json!({"engine": "codex", "id": configured["model"], "name": configured["model"], "provider": "Codex", "costLabel": cost, "available": true, "variants": ["low", "medium", "high"]}));
        }
        for (id, name) in [("", t("ai.accountDefaultModel", &[])), ("sonnet", "Sonnet".into()), ("opus", "Opus".into()), ("haiku", "Haiku".into())] {
            let variants: Vec<&str> = match id {
                "haiku" => vec![],
                "opus" => vec!["low", "medium", "high", "xhigh", "max"],
                _ => vec!["low", "medium", "high"],
            };
            models.push(json!({"engine": "claude", "id": id, "name": name, "provider": "Claude Code", "costLabel": cost, "available": true, "variants": variants}));
        }
        models.push(json!({"engine": "grok", "id": "grok-4.7", "name": "Grok 4.7", "provider": "xAI", "costLabel": "xAI API", "available": true, "variants": ["low", "medium", "high", "xhigh"]}));
        models.push(json!({"engine": "grok-cli", "id": "", "name": t("ai.accountDefaultModel", &[]), "provider": "Grok CLI", "costLabel": cost, "available": true, "variants": []}));
        json!({"models": models, "settings": self.settings.get(), "configured": configured, "error": oc.error})
    }
}

async fn write_close(sock: &mut tokio::net::TcpStream, s: String) {
    use tokio::io::AsyncWriteExt as _;
    let _ = sock.write_all(s.as_bytes()).await;
    let _ = sock.shutdown().await;
}

fn run_id_of(get: &(dyn Fn(&str) -> Option<Value> + Sync)) -> String {
    get("runId").and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}

/// `fs.mkdtempSync(prefix)`: prefix + 6 random characters.
fn mkdtemp(prefix: &Path) -> Result<String, String> {
    const CH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    for _ in 0..100 {
        let mut r = [0u8; 6];
        let _ = getrandom::getrandom(&mut r);
        let suffix: String = r.iter().map(|b| CH[*b as usize % CH.len()] as char).collect();
        let p = format!("{}{suffix}", prefix.to_string_lossy());
        if std::fs::create_dir(&p).is_ok() {
            return Ok(p);
        }
    }
    Err("mkdtemp failed".into())
}

fn opencode_event(m: &Value, emit: &dyn Fn(&str, Option<Value>)) {
    let ty = m.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let part = m.get("part");
    match ty {
        "text" if truthy(part.and_then(|p| p.get("text"))) => emit("text", part.and_then(|p| p.get("text")).cloned()),
        "text" => {}
        "tool_use" => {
            let name = part.and_then(|p| p.get("tool")).filter(|v| truthy(Some(v))).map(|v| js_str(Some(v))).unwrap_or_else(|| l("en103.main.agentBridge.chartTool"));
            emit("status", Some(json!(t("en103.main.agentBridge.toolUseA", &[("name", name)]))));
        }
        "error" => {
            let e = m.get("error");
            let msg = e
                .and_then(|e| e.get("data"))
                .and_then(|d| d.get("message"))
                .filter(|v| truthy(Some(v)))
                .or_else(|| e.and_then(|e| e.get("message")).filter(|v| truthy(Some(v))))
                .cloned()
                .unwrap_or_else(|| json!(l("en103.main.agentBridge.opencodeError")));
            emit("error", Some(msg));
        }
        "step_finish" => {
            let cost = part.and_then(|p| p.get("cost")).filter(|v| truthy(Some(v)));
            let extra = cost.map(|c| format!(" · ${}", to_fixed(super::ui_common::to_number(c), 4))).unwrap_or_default();
            emit("meta", Some(json!(format!("{}{extra}", l("en103.main.agentBridge.stepDone")))));
        }
        _ => {}
    }
}

fn claude_event(m: &Value, emit: &dyn Fn(&str, Option<Value>), streamed: &mut bool) {
    let ty = m.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let ev = m.get("event");
    let ev_ty = ev.and_then(|e| e.get("type")).and_then(|t| t.as_str()).unwrap_or("");
    if ty == "system" && m.get("subtype") == Some(&json!("init")) && truthy(m.get("model")) {
        emit("meta", Some(json!(t("en103.main.agentBridge.usedModel", &[("model", js_str(m.get("model")))]))));
    } else if ty == "stream_event" && ev_ty == "content_block_delta" && ev.and_then(|e| e.get("delta")).and_then(|d| d.get("type")) == Some(&json!("text_delta")) {
        *streamed = true;
        emit("text", ev.and_then(|e| e.get("delta")).and_then(|d| d.get("text")).cloned());
    } else if ty == "stream_event" && ev_ty == "content_block_start" && ev.and_then(|e| e.get("content_block")).and_then(|c| c.get("type")) == Some(&json!("tool_use")) {
        let name = js_str(ev.and_then(|e| e.get("content_block")).and_then(|c| c.get("name")));
        let name = name.strip_prefix("mcp__openalgo-rust__").unwrap_or(&name).to_string();
        emit("status", Some(json!(t("en103.main.agentBridge.toolUseB", &[("name", name)]))));
    } else if ty == "stream_event" && ev_ty == "content_block_delta" {
        *streamed = true;
    } else if ty == "assistant" && !*streamed {
        if let Some(list) = m.get("message").and_then(|x| x.get("content")).and_then(|c| c.as_array()) {
            for c in list {
                if c.get("type") == Some(&json!("text")) && truthy(c.get("text")) {
                    emit("text", c.get("text").cloned());
                }
            }
        }
    } else if ty == "result" {
        if truthy(m.get("is_error")) && truthy(m.get("result")) {
            let r = m.get("result").cloned().unwrap();
            let login = rx(r"(?i)not logged in|login").is_match(&js_str(Some(&r)));
            emit("error", Some(if login { json!(l("en103.main.agentBridge.claudeLogin")) } else { r }));
        }
        let ms = m.get("duration_ms").filter(|v| truthy(Some(v))).map(super::ui_common::to_number).unwrap_or(0.0);
        let cost = m.get("total_cost_usd").filter(|v| truthy(Some(v))).map(|c| format!(" · ${}", to_fixed(super::ui_common::to_number(c), 4))).unwrap_or_default();
        emit("meta", Some(json!(format!("{}{cost}", t("en103.main.agentBridge.seconds", &[("n", to_fixed(ms / 1000.0, 1))])))));
    }
}

// ---------------------------------------------------------------- channels
fn payload(c: &Call) -> Value {
    let p = crate::ipc::unwrap(c.arg(0).clone());
    if super::ui_common::falsy(&p) {
        json!({})
    } else {
        p
    }
}
fn field(p: &Value, k: &str) -> Option<Value> {
    p.as_object().and_then(|o| o.get(k)).cloned()
}
/// `{ok:true,data}` with data already IPC-encoded, or `{ok:false,error:{message}}`.
fn envelope(r: Result<Value, String>) -> Value {
    match r {
        Ok(d) => json!({"ok": true, "data": d}),
        Err(e) => json!({"ok": false, "error": {"message": e}}),
    }
}
fn enc(v: Value) -> Value {
    crate::ipc::wrap(v)
}

// ---------------------------------------------------------------- 4.0.9: two CLI accounts per company
// 기본 = the CLI's own folder (~/.claude or CLAUDE_CONFIG_DIR, CODEX_HOME or ~/.codex); 계정 2 = <userData>/cli-accounts/<engine>-2,
// handed to the CLI as CLAUDE_CONFIG_DIR / CODEX_HOME. Which one the AI tab runs with: cli-accounts.json
// {"claude":{"extra":true,"active":"extra"},"codex":{...}}. The in-app runs pass their MCP config per run, so only the folder changes.
pub const ACCOUNT_DEFAULT: &str = "default";
pub const ACCOUNT_EXTRA: &str = "extra";
fn account_key(engine: &str) -> &'static str {
    if engine == "claude" {
        "CLAUDE_CONFIG_DIR"
    } else {
        "CODEX_HOME"
    }
}
/// the claims of a JWT (Codex keeps the signed-in account's e-mail and plan in auth.json's id_token); nothing is verified or kept
fn jwt_claims(token: &str) -> Value {
    use base64::Engine as _;
    token
        .split('.')
        .nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}
impl Bridge {
    fn accounts_file(&self) -> PathBuf {
        self.ctx.user_data.join("cli-accounts.json")
    }
    fn accounts_doc(&self) -> Value {
        std::fs::read_to_string(self.accounts_file()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v.is_object()).unwrap_or_else(|| json!({}))
    }
    fn account_dir(&self, engine: &str) -> PathBuf {
        self.ctx.user_data.join("cli-accounts").join(format!("{engine}-2"))
    }
    fn has_extra(&self, engine: &str) -> bool {
        truthy(self.accounts_doc()[engine].get("extra")) && self.account_dir(engine).is_dir()
    }
    pub fn active_account(&self, engine: &str) -> &'static str {
        if self.accounts_doc()[engine]["active"] == ACCOUNT_EXTRA && self.has_extra(engine) {
            ACCOUNT_EXTRA
        } else {
            ACCOUNT_DEFAULT
        }
    }
    /// the variable that points the CLI at an account (None: its own default folder)
    fn account_env(&self, engine: &str, account: &str) -> Option<(String, String)> {
        (account == ACCOUNT_EXTRA && self.has_extra(engine)).then(|| (account_key(engine).to_string(), self.account_dir(engine).to_string_lossy().to_string()))
    }
    fn account_spec(&self, engine: &str, account: &str) -> Option<EnvSpec> {
        self.account_env(engine, account).map(|(k, v)| EnvSpec::cli().with(&k, &v))
    }
    fn account_home(&self, engine: &str, account: &str) -> PathBuf {
        match self.account_env(engine, account) {
            Some((_, d)) => PathBuf::from(d),
            None if engine == "claude" => std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".claude")),
            None => self.codex_home.clone(),
        }
    }
    /// one account line of the card: signed in?, e-mail, plan, and whether outside sessions have the MCP registration
    async fn account_info(&self, engine: &str, account: &str, exe: Option<&str>) -> Value {
        let spec = self.account_spec(engine, account);
        let mut v = json!({"id": account, "active": self.active_account(engine) == account, "state": "missing", "mcp": false});
        let Some(exe) = exe else { return v };
        if engine == "claude" {
            let (st, mcp) = tokio::join!(run(exe, &["auth", "status"], 10000, None, spec.as_ref()), run(exe, &["mcp", "get", "openalgo-rust"], 10000, None, spec.as_ref()));
            let j: Value = serde_json::from_str(&st.out).unwrap_or(Value::Null);
            v["state"] = json!(if j.is_null() { "unknown" } else if truthy(j.get("loggedIn")) { "authenticated" } else { "signedOut" });
            v["email"] = j.get("email").cloned().unwrap_or(Value::Null);
            v["plan"] = j.get("subscriptionType").cloned().unwrap_or(Value::Null);
            let out = mcp.out.to_lowercase();
            v["mcp"] = json!(mcp.code == 0 && out.contains(&resolve_path(&self.mcp_command).to_lowercase()) && out.contains(MCP_ARG));
        } else {
            let (st, mcp) = tokio::join!(run(exe, &["login", "status"], 10000, None, spec.as_ref()), run(exe, &["mcp", "get", "openalgo-rust", "--json"], 10000, None, spec.as_ref()));
            let message = format!("{}\n{}", st.out, st.err);
            v["state"] = json!(if st.code == 0 && rx(r"(?i)logged in|authenticated").is_match(&message) {
                "authenticated"
            } else if rx(r"(?i)not logged|log in|login required").is_match(&message) {
                "signedOut"
            } else {
                "unknown"
            });
            let auth: Value = std::fs::read_to_string(self.account_home(engine, account).join("auth.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            let claims = jwt_claims(&js_str(auth.pointer("/tokens/id_token")));
            v["email"] = claims.get("email").cloned().unwrap_or(Value::Null);
            v["plan"] = claims.pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type").cloned().unwrap_or(Value::Null);
            let reg: Value = serde_json::from_str(&mcp.out).unwrap_or(Value::Null);
            v["mcp"] = json!(mcp.code == 0 && truthy(reg.get("transport")) && reg.get("enabled") != Some(&json!(false)));
        }
        v
    }
    async fn engine_accounts(&self, engine: &str, exe: Option<&str>) -> Value {
        let mut out = vec![self.account_info(engine, ACCOUNT_DEFAULT, exe).await];
        if self.has_extra(engine) {
            out.push(self.account_info(engine, ACCOUNT_EXTRA, exe).await);
        }
        json!(out)
    }
    /// sign-in console window for an account (the CLI's own login: browser or key, typed by the user)
    fn login_window(&self, exe: &str, args: &[&str], engine: &str, account: &str) -> Result<(), String> {
        if !cfg!(windows) {
            return Err("login window: Windows only".into());
        }
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.args(["/c", "start", &t("main.agentBridge.claudeLoginWindow", &[]), exe]).args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if let Some((k, v)) = self.account_env(engine, account) {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(0x0000_0008 | 0x0000_0200); // detached: DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        }
        cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    /// ai:account {op: add | remove | use | login, engine, account}
    pub async fn account_op(&self, p: &Value) -> Result<Value, String> {
        let engine = js_str(p.get("engine"));
        let op = js_str(p.get("op"));
        let account = if js_str(p.get("account")) == ACCOUNT_EXTRA { ACCOUNT_EXTRA } else { ACCOUNT_DEFAULT };
        if engine != "claude" && engine != "codex" {
            return Err(format!("unknown engine {engine}"));
        }
        let e = engine.as_str();
        let mut doc = self.accounts_doc();
        if !doc[e].is_object() {
            doc[e] = json!({});
        }
        match op.as_str() {
            "add" => {
                std::fs::create_dir_all(self.account_dir(e)).map_err(|x| x.to_string())?;
                doc[e]["extra"] = json!(true);
            }
            "remove" => {
                doc[e]["extra"] = json!(false);
                doc[e]["active"] = json!(ACCOUNT_DEFAULT);
                let _ = std::fs::remove_dir_all(self.account_dir(e));
            }
            "use" => {
                if account == ACCOUNT_EXTRA && !self.has_extra(e) {
                    return Err(format!("no second {e} account"));
                }
                doc[e]["active"] = json!(account);
            }
            "login" => {
                let exe = if e == "claude" { self.find_claude().await } else { self.find_codex().await };
                let Some(exe) = exe else { return Err(l(if e == "claude" { "en103.main.agentBridge.claudeCliMissingInstall" } else { "en103.main.agentBridge.codexCliMissing" })) };
                self.login_window(&exe, if e == "claude" { &["auth", "login"] } else { &["login"] }, e, account)?;
                return Ok(json!({"engine": e, "op": op, "login": true}));
            }
            _ => return Err(format!("unknown op {op}")),
        }
        std::fs::write(self.accounts_file(), serde_json::to_string_pretty(&doc).unwrap_or_default()).map_err(|x| x.to_string())?;
        *self.status_cache.lock().unwrap() = None;
        *self.auth_cache.lock().unwrap() = None;
        Ok(json!({"engine": e, "op": op, "active": self.active_account(e)}))
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    // contract test: this harness process is the MCP server instead (`--mcp-server` until main.rs dispatches it)
    if test_mode(ctx) && std::env::var("PENNY_S10_MCP_SERVER").as_deref() == Ok("1") {
        std::process::exit(super::mcp_server::run_mcp_server(std::env::args().collect()));
    }
    if ctx.app.is_some() {
        bridge(ctx);
    }
    r.handle("ai:models", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(Ok(enc(b.models(truthy(field(&p, "refresh").as_ref())).await))))
    });
    r.handle("ai:grok-save", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(b.grok.save(&field(&p, "key").unwrap_or(Value::Null)).map(enc)))
    });
    r.handle("ai:status", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(Ok(enc(b.status(truthy(field(&p, "refresh").as_ref())).await))))
    });
    r.handle("ai:settings-get", |c| async move { Ok(envelope(Ok(enc(bridge(&c.ctx).settings.get())))) });
    r.handle("ai:settings-save", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        let r = b.settings.save(&p).map(|saved| {
            c.ctx.emit_all("ai:settings-changed", vec![enc(saved.clone())]);
            enc(saved)
        });
        Ok(envelope(r))
    });
    r.handle("ai:probe", |c| async move {
        let b = bridge(&c.ctx);
        let r = async {
            let s = b.run_tool("get_app_state", json!({}), Some(json!(c.win))).await?;
            let undefined = s.is_none();
            let Some(s) = s.filter(|s| !s.is_null()) else {
                return Err(format!("Cannot read properties of {} (reading 'activeChart')", if undefined { "undefined" } else { "null" }));
            };
            let chart = s.get("activeChart").filter(|v| !v.is_null());
            // undefined fields are dropped (codec.encode on the sidecar path)
            let mut o = json!({"ok": true, "at": now_iso()});
            for (k, v) in [("symbol", chart.and_then(|a| a.get("symbol"))), ("interval", chart.and_then(|a| a.get("interval"))), ("provider", s.get("provider"))] {
                if let Some(v) = v {
                    o[k] = crate::ipc::wrap(v.clone());
                }
            }
            Ok(o)
        }
        .await;
        Ok(envelope(r))
    });
    r.handle("ai:guide", |c| async move {
        if let Some(_app) = c.ctx.app.as_ref() {
            let _ = tauri_plugin_opener::open_url("https://learn.chatgpt.com/docs/projects", None::<&str>);
        }
        // `{ok:true,data:undefined}`: codec.encode drops the undefined key on the sidecar path
        Ok(json!({"ok": true}))
    });
    r.handle("ai:account", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(b.account_op(&p).await.map(enc)))
    });
    r.handle("ai:unregister", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(b.unregister_engine(field(&p, "engine").as_ref(), &js_str(p.get("account"))).await.map(enc)))
    });
    r.handle("ai:register", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(b.register_engine(field(&p, "engine").as_ref(), &js_str(p.get("account"))).await.map(enc)))
    });
    r.handle("ai:run", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(b.start(c.win, p, Sink::Window(c.win)).await.map(enc)))
    });
    // runs started by trading-agents in the sidecar (rust-host/hosted/agent-bridge.cjs): events go back to the sidecar
    r.handle("__ai:run-relay", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(b.start(c.win, p, Sink::Sidecar).await.map(enc)))
    });
    // Windows voice typing (Win+H types into the focused input)
    r.handle("voice:dictate", |c| async move {
        if !cfg!(windows) {
            return Ok(envelope(Err(l("en103.main.agentBridge.winOnly"))));
        }
        if test_mode(&c.ctx) {
            return Ok(envelope(Err("voice:dictate is not run in the contract harness".into())));
        }
        let ps = "Add-Type -Namespace W -Name K -MemberDefinition '[DllImport(\"user32.dll\")] public static extern void keybd_event(byte b,byte s,uint f,UIntPtr e);';$d=@(0x5B,0x48);foreach($k in $d){[W.K]::keybd_event($k,0,0,[UIntPtr]::Zero)};[array]::Reverse($d);foreach($k in $d){[W.K]::keybd_event($k,0,2,[UIntPtr]::Zero)}";
        let r = run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", ps], 8000, None, None).await;
        Ok(envelope(if r.code == 0 {
            Ok(json!({}))
        } else {
            let m = format!("Command failed: powershell.exe -NoProfile -NonInteractive -Command {ps}\n{}", r.err);
            Err(t("en103.main.agentBridge.micFail", &[("message", m)]))
        }))
    });
    r.handle("ai:cancel", |c| async move {
        let b = bridge(&c.ctx);
        let p = payload(&c);
        Ok(envelope(Ok(enc(b.cancel(&field(&p, "runId").unwrap_or(Value::Null))))))
    });
}

/// will-quit hook for main.rs (`app.on('will-quit')`): cancel runs, remove our `agent-bridge.json`.
#[allow(dead_code)] // STAGE10-TODO(main.rs): call at exit
pub fn shutdown() {
    if let Some(b) = BRIDGE.get() {
        b.shutdown();
    }
}
